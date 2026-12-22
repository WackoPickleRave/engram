use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{Local, TimeZone};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{mpsc, Mutex};

use engram_core::codex::rpc_client::{
    extract_reasoning_summary, extract_tool_call_summary, CodexRpcClient, CodexTransport,
};
use engram_core::config::{
    render_codex_config_toml, AppConfig, CodexConfig, DialogueConfig, MemoryConfig, VoiceConfig,
};
use engram_core::skills::{ensure_skills_symlink, seed_skills_dir};
use engram_core::dialogue::fsm::{AudioClipPublisher, DialogueFsm, StationBridge};
use engram_core::dialogue::thread_lifecycle::VoiceThreadAction;
use engram_core::http_server::EngramHttpServer;
use engram_core::memory::{
    bootstrap_obsidian_vault, build_vault_graph, clear_voice_thread_id, format_history_entry,
    load_profile_instructions, load_voice_thread_id, load_voice_thread_record, read_vault_note,
    redact_secrets, save_voice_thread_id, save_voice_thread_record, truncate_utf8_safe,
    HistoryArchiver, HistoryTurnEntry, NoteReadError, ToolCallSummary, VoiceThreadRecord,
    DEFAULT_PROFILE_TEMPLATE, PROFILE_MAX_BYTES,
};
use engram_core::ml_client::MockMlClient;
use engram_core::state::StateStore;

#[derive(Clone)]
struct MockMemoryCodexTransport {
    fail_resume: Arc<std::sync::atomic::AtomicBool>,
    fail_compact: Arc<std::sync::atomic::AtomicBool>,
    next_thread_seq: Arc<std::sync::atomic::AtomicU64>,
    sent_requests: Arc<Mutex<Vec<(String, Value)>>>,
    tx_in: mpsc::UnboundedSender<Option<Value>>,
    rx_in: Arc<Mutex<Option<mpsc::UnboundedReceiver<Option<Value>>>>>,
}

impl MockMemoryCodexTransport {
    fn new(fail_resume: bool) -> Arc<Self> {
        let (tx_in, rx_in) = mpsc::unbounded_channel();
        Arc::new(Self {
            fail_resume: Arc::new(std::sync::atomic::AtomicBool::new(fail_resume)),
            fail_compact: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            next_thread_seq: Arc::new(std::sync::atomic::AtomicU64::new(42)),
            sent_requests: Arc::new(Mutex::new(Vec::new())),
            tx_in,
            rx_in: Arc::new(Mutex::new(Some(rx_in))),
        })
    }
}

#[async_trait]
impl CodexTransport for MockMemoryCodexTransport {
    async fn start(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn send(&self, payload: Value) -> anyhow::Result<()> {
        let id = payload.get("id").cloned();
        let method = payload
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let params = payload.get("params").cloned().unwrap_or(json!({}));
        self.sent_requests.lock().await.push((method.clone(), params.clone()));

        let Some(id) = id else {
            return Ok(());
        };

        let response = match method.as_str() {
            "initialize" => json!({ "jsonrpc": "2.0", "id": id, "result": { "serverInfo": { "name": "mock" } } }),
            "account/read" => json!({ "jsonrpc": "2.0", "id": id, "result": { "authenticated": true, "account": { "type": "chatgpt", "planType": "plus" } } }),
            "thread/resume" => {
                if self.fail_resume.load(std::sync::atomic::Ordering::SeqCst) {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": "Thread not found" } })
                } else {
                    let tid = params
                        .get("threadId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("thr-resumed");
                    json!({ "jsonrpc": "2.0", "id": id, "result": { "thread": { "id": tid } } })
                }
            }
            "thread/start" => {
                let seq = self
                    .next_thread_seq
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                json!({ "jsonrpc": "2.0", "id": id, "result": { "thread": { "id": format!("thr-new-{seq}") } } })
            }
            "thread/compact/start" => {
                if self.fail_compact.load(std::sync::atomic::Ordering::SeqCst) {
                    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": "Compact failed" } })
                } else {
                    json!({ "jsonrpc": "2.0", "id": id, "result": {} })
                }
            }
            _ => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        };
        let _ = self.tx_in.send(Some(response));
        Ok(())
    }

    async fn receive(&self) -> anyhow::Result<Option<Value>> {
        let mut guard = self.rx_in.lock().await;
        let Some(rx) = guard.as_mut() else {
            return Ok(None);
        };
        Ok(rx.recv().await.flatten())
    }

    async fn close(&self) -> anyhow::Result<()> {
        let _ = self.tx_in.send(None);
        Ok(())
    }
}

struct NoopStation;

#[async_trait]
impl StationBridge for NoopStation {
    async fn send_run_start(&self) {}
    async fn send_stt_end(&self, _text: &str) {}
    async fn send_run_end(&self) {}
    async fn announce(
        &self,
        _media_url: &str,
        _text: &str,
        _start_conversation: bool,
        _timeout: Duration,
    ) -> bool {
        true
    }
}

struct NoopPublisher;

#[async_trait]
impl AudioClipPublisher for NoopPublisher {
    fn create_stream_clip(&self, _sample_rate: u32) -> (String, String) {
        ("clip-1".to_string(), "http://127.0.0.1:8095/tts/clip-1.wav".to_string())
    }
    async fn push_pcm_chunk(&self, _clip_id: &str, _pcm16: Vec<u8>) {}
    async fn finish_clip(&self, _clip_id: &str) {}
    async fn abort_clip(&self, _clip_id: &str) {}
    fn create_static_wav_clip(&self, _pcm16: &[u8], _sample_rate: u32) -> (String, String) {
        ("clip-2".to_string(), "http://127.0.0.1:8095/tts/clip-2.wav".to_string())
    }
}

#[test]
fn test_bootstrap_vault_is_idempotent_and_loads_profile_safely() {
    let tmp = TempDir::new().unwrap();
    let vault = tmp.path().join("vault");
    let workdir = tmp.path().join("workspace");
    fs::create_dir_all(&workdir).unwrap();

    bootstrap_obsidian_vault(&vault, Some(&workdir)).unwrap();
    assert!(vault.join("ENGRAM/Memory").is_dir());
    assert!(vault.join("ENGRAM/History").is_dir());
    let profile_path = vault.join("ENGRAM/Profile.md");
    assert!(profile_path.is_file());
    assert_eq!(fs::read_to_string(&profile_path).unwrap(), DEFAULT_PROFILE_TEMPLATE);
    assert!(workdir.join("vault").symlink_metadata().is_ok());

    // Untouched default template should be skipped when building Codex instructions.
    assert_eq!(load_profile_instructions(&vault), None);

    // Custom profile content is preserved across re-bootstrap and truncated safely at 3 KB.
    let custom_header = "---\ntags: [engram/profile]\n---\nВладелец: Валерий. ";
    let repeated = "Любит эспрессо и умный дом на Rust. ".repeat(150);
    let full_profile = format!("{custom_header}{repeated}");
    fs::write(&profile_path, &full_profile).unwrap();

    bootstrap_obsidian_vault(&vault, Some(&workdir)).unwrap();
    assert_eq!(fs::read_to_string(&profile_path).unwrap(), full_profile);

    let loaded = load_profile_instructions(&vault).expect("profile should load");
    assert!(loaded.starts_with("---\ntags: [engram/profile]\n---\nВладелец: Валерий."));
    assert!(loaded.ends_with("\n..."));
    assert!(loaded.len() <= PROFILE_MAX_BYTES + 4);
}

#[test]
fn test_history_formatting_secret_redaction_and_concurrent_archiving() {
    let ts = Local.with_ymd_and_hms(2026, 12, 2, 14, 30, 5).unwrap();
    let entry = HistoryTurnEntry {
        timestamp: ts,
        user_text: "Проверь Bearer super_secret_token_12345 и sk-proj-abcdef1234567890abcd"
            .to_string(),
        reasoning_summaries: vec!["Ищу заметку в ENGRAM/Memory".to_string()],
        tool_calls: vec![ToolCallSummary {
            name: "obsidian-hybrid-search/search".to_string(),
            summary: "completed ({\"query\":\"ENGRAM_ADMIN_TOKEN=mysecret99\"})".to_string(),
        }],
        assistant_text: "Готово, токен не сохранён.".to_string(),
    };

    let md = format_history_entry(&entry);
    assert!(md.starts_with("## 14:30:05 — Проверь Bearer [REDACTED] и [REDACTED_KEY]"));
    assert!(md.contains("**Пользователь:** Проверь Bearer [REDACTED] и [REDACTED_KEY]"));
    assert!(md.contains("> [!note]- Рассуждения\n> Ищу заметку в ENGRAM/Memory"));
    assert!(md.contains("> [!info]- Инструменты\n> - `obsidian-hybrid-search/search`: completed ({\"query\":\"ENGRAM_ADMIN_TOKEN=[REDACTED]\"})"));
    assert!(md.contains("**ENGRAM:** Готово, токен не сохранён."));
    assert!(!md.contains("super_secret_token_12345"));
    assert!(!md.contains("sk-proj-abcdef1234567890abcd"));
    assert!(!md.contains("mysecret99"));

    assert_eq!(
        redact_secrets("Authorization: Bearer abcdefgh123456"),
        "Authorization: Bearer [REDACTED]"
    );
}

#[tokio::test]
async fn test_history_archiver_serializes_concurrent_writes() {
    let tmp = TempDir::new().unwrap();
    let vault = tmp.path().join("vault");
    let archiver = HistoryArchiver::new(vault.clone());
    let ts = Local.with_ymd_and_hms(2026, 12, 2, 10, 0, 0).unwrap();

    for i in 0..10 {
        archiver.record_turn(HistoryTurnEntry {
            timestamp: ts,
            user_text: format!("Вопрос номер {i}"),
            reasoning_summaries: vec![],
            tool_calls: vec![],
            assistant_text: format!("Ответ номер {i}"),
        });
    }

    let expected_file = vault.join("ENGRAM/History/2026-12-02.md");
    for _ in 0..40 {
        if let Ok(content) = fs::read_to_string(&expected_file) {
            if content.matches("**ENGRAM:** Ответ номер").count() == 10 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let content = fs::read_to_string(&expected_file).unwrap();
    assert!(content.starts_with("---\ndate: 2026-12-02\ntags: [engram/history]\n---\n\n"));
    assert_eq!(content.matches("---\ndate: 2026-12-02").count(), 1);
    assert_eq!(content.matches("**Пользователь:** Вопрос номер").count(), 10);
    assert_eq!(content.matches("**ENGRAM:** Ответ номер").count(), 10);
}

#[tokio::test]
async fn test_voice_thread_persistence_resume_fallback_and_reset() {
    let tmp = TempDir::new().unwrap();
    let vault = tmp.path().join("vault");
    bootstrap_obsidian_vault(&vault, None).unwrap();
    fs::write(
        vault.join("ENGRAM/Profile.md"),
        "---\ntags: [engram/profile]\n---\nХозяин предпочитает краткие ответы.",
    )
    .unwrap();

    let thread_file = tmp.path().join("data/voice_thread.json");
    save_voice_thread_id(&thread_file, "thr-saved-1").unwrap();
    assert_eq!(
        load_voice_thread_id(&thread_file).as_deref(),
        Some("thr-saved-1")
    );

    // 1) Successful thread/resume
    let transport_ok = MockMemoryCodexTransport::new(false);
    let client_ok = CodexRpcClient::new(
        CodexConfig::default(),
        Some(StateStore::new(false)),
        Some(transport_ok.clone()),
    );
    client_ok.start().await.unwrap();

    let fsm_ok = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&client_ok),
        Arc::new(NoopStation),
        Arc::new(NoopPublisher),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm_ok
        .configure_memory(
            MemoryConfig {
                obsidian_vault_path: vault.clone(),
                voice_thread_file: thread_file.clone(),
                ..Default::default()
            },
            HistoryArchiver::noop(),
        )
        .await;

    let resumed = fsm_ok.ensure_voice_thread().await.unwrap();
    assert_eq!(resumed, "thr-saved-1");
    assert!(transport_ok
        .sent_requests
        .lock()
        .await
        .iter()
        .any(|(m, _)| m == "thread/resume"));

    // Reset clears both memory and persisted file
    fsm_ok.reset_voice_thread().await;
    assert_eq!(load_voice_thread_id(&thread_file), None);

    // 2) Failed thread/resume falls back to thread/start with Profile.md injected and saves new ID
    save_voice_thread_id(&thread_file, "thr-expired-99").unwrap();
    let transport_fail = MockMemoryCodexTransport::new(true);
    let client_fail = CodexRpcClient::new(
        CodexConfig::default(),
        Some(StateStore::new(false)),
        Some(transport_fail.clone()),
    );
    client_fail.start().await.unwrap();

    let fsm_fail = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&client_fail),
        Arc::new(NoopStation),
        Arc::new(NoopPublisher),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm_fail
        .configure_memory(
            MemoryConfig {
                obsidian_vault_path: vault.clone(),
                voice_thread_file: thread_file.clone(),
                ..Default::default()
            },
            HistoryArchiver::noop(),
        )
        .await;

    let started = fsm_fail.ensure_voice_thread().await.unwrap();
    assert_eq!(started, "thr-new-42");
    assert_eq!(
        load_voice_thread_id(&thread_file).as_deref(),
        Some("thr-new-42")
    );

    let reqs = transport_fail.sent_requests.lock().await;
    let start_params = reqs
        .iter()
        .find(|(m, _)| m == "thread/start")
        .map(|(_, p)| p)
        .expect("thread/start should be called on resume failure");
    let instructions = start_params["developerInstructions"].as_str().unwrap();
    assert!(instructions.contains("engram-memory-mcp"));
    assert!(instructions.contains("Хозяин предпочитает краткие ответы."));

    clear_voice_thread_id(&thread_file).unwrap();
    assert_eq!(load_voice_thread_id(&thread_file), None);
}

#[test]
fn test_render_codex_config_toml_and_sync_obsidian_skill() {
    let tmp = TempDir::new().unwrap();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let tpl_path = repo_root.join("core/config/codex_config.toml.template");
    let out_toml = tmp.path().join("codex/config.toml");
    let mut env = HashMap::new();
    env.insert(
        "ENGRAM_CORE_INTERNAL_URL".to_string(),
        "http://127.0.0.1:18099".to_string(),
    );

    assert!(render_codex_config_toml(&tpl_path, &out_toml, &env).unwrap());
    let rendered = fs::read_to_string(&out_toml).unwrap();
    assert!(rendered.contains("[mcp_servers.engram-memory-mcp]"));
    assert!(rendered.contains("command = \"engram-memory-mcp\""));
    assert!(rendered.contains("args = [\"--transport\", \"stdio\"]"));
    assert!(rendered.contains("ENGRAM_CORE_INTERNAL_URL = \"http://127.0.0.1:18099\""));
    assert!(!rendered.contains("obsidian-hybrid-search"));

    let seed_dir = repo_root.join("core/skills");
    let skills_dir = tmp.path().join("skills");
    let user_home = tmp.path().join("user_home");
    seed_skills_dir(&[seed_dir.as_path()], &skills_dir).unwrap();
    ensure_skills_symlink(Some(&user_home), &skills_dir).unwrap();
    assert!(skills_dir.join("engram-memory/SKILL.md").is_file());
    assert!(user_home
        .join(".agents/skills/engram-memory/SKILL.md")
        .is_file());
}

#[test]
fn test_extract_reasoning_and_tool_call_summaries() {
    let reasoning_item = json!({
        "type": "reasoning",
        "summary": [
            { "type": "summary_text", "text": "Ищу заметку про кофе." },
            { "type": "summary_text", "text": "Проверяю ENGRAM/Profile.md." }
        ]
    });
    assert_eq!(
        extract_reasoning_summary(&reasoning_item).as_deref(),
        Some("Ищу заметку про кофе.\nПроверяю ENGRAM/Profile.md.")
    );

    let mcp_item = json!({
        "type": "mcpToolCall",
        "server": "obsidian-hybrid-search",
        "tool": "search",
        "status": "completed",
        "arguments": { "query": "кофе" }
    });
    assert_eq!(
        extract_tool_call_summary(&mcp_item),
        Some((
            "obsidian-hybrid-search/search".to_string(),
            "completed ({\"query\":\"кофе\"})".to_string()
        ))
    );

    let cmd_item = json!({
        "type": "commandExecution",
        "command": ["ls", "-la", "/var/lib/engram/vault"],
        "status": "completed"
    });
    assert_eq!(
        extract_tool_call_summary(&cmd_item),
        Some((
            "shell".to_string(),
            "completed: `ls -la /var/lib/engram/vault`".to_string()
        ))
    );
}

#[test]
fn test_build_vault_graph_parses_links_tags_groups_and_ignores_hidden_and_code() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();

    fs::create_dir_all(vault.join("ENGRAM/Memory")).unwrap();
    fs::create_dir_all(vault.join("ENGRAM/History")).unwrap();
    fs::create_dir_all(vault.join("Projects")).unwrap();
    fs::create_dir_all(vault.join(".obsidian")).unwrap();
    fs::create_dir_all(vault.join(".git")).unwrap();

    fs::write(vault.join(".obsidian/workspace.md"), "# Secret hidden").unwrap();
    fs::write(vault.join(".git/HEAD.md"), "# Git hidden").unwrap();

    fs::write(
        vault.join("ENGRAM/Profile.md"),
        "---\ntags: [engram/profile, дом]\n---\n# Профиль владельца\n\n\
         См. [[coffee]], [[ENGRAM/Memory/coffee|кофе]], [[Projects/SmartHome#Setup]].\n\
         Также упоминание [[Несуществующая заметка]].\n\
         ```markdown\n[[IgnoredInCode]] #ignored_tag\n```\n\
         Инлайн `[[IgnoredInline]] #ignored_inline` не считается.\n",
    )
    .unwrap();

    fs::write(
        vault.join("ENGRAM/Memory/coffee.md"),
        "---\ntitle: Любимый кофе\ntags:\n  - утро\n  - привычки\n---\n\
         Пью фильтр-кофе #напитки.\n",
    )
    .unwrap();

    fs::write(
        vault.join("ENGRAM/History/2026-12-02.md"),
        "---\ndate: 2026-12-02\ntags: [engram/history]\n---\n\
         ## 09:00:00 — Привет\n\nСвязано с [[Profile]] и [[Несуществующая заметка]].\n",
    )
    .unwrap();

    fs::write(
        vault.join("Projects/SmartHome.md"),
        "# Умный дом\n\nНастройка сервера #дом.\n",
    )
    .unwrap();

    let graph = build_vault_graph(vault).unwrap();
    assert!(graph.ok);
    assert_eq!(graph.stats.notes, 4);
    assert_eq!(graph.stats.history, 1);
    assert_eq!(graph.stats.tags, 6); // engram/profile, дом, утро, привычки, напитки, engram/history

    let by_id: HashMap<String, _> = graph
        .nodes
        .iter()
        .map(|n| (n.id.clone(), n.clone()))
        .collect();

    assert!(!by_id.contains_key(".obsidian/workspace"));
    assert!(!by_id.contains_key(".git/HEAD"));
    assert!(!by_id.contains_key("IgnoredInCode"));
    assert!(!by_id.contains_key("IgnoredInline"));

    let profile = &by_id["ENGRAM/Profile"];
    assert_eq!(profile.group, "profile");
    assert_eq!(profile.title, "Профиль владельца");
    assert_eq!(profile.degree, 4); // coffee, SmartHome, Несуществующая заметка, History (deduped coffee!)

    let coffee = &by_id["ENGRAM/Memory/coffee"];
    assert_eq!(coffee.group, "memory");
    assert_eq!(coffee.title, "Любимый кофе");
    assert!(coffee.tags.contains(&"утро".to_string()));
    assert!(coffee.tags.contains(&"привычки".to_string()));
    assert!(coffee.tags.contains(&"напитки".to_string()));
    assert!(!coffee.tags.contains(&"ignored_tag".to_string()));

    let history = &by_id["ENGRAM/History/2026-12-02"];
    assert_eq!(history.group, "history");

    let smart_home = &by_id["Projects/SmartHome"];
    assert_eq!(smart_home.group, "note");

    let unresolved = &by_id["Несуществующая заметка"];
    assert_eq!(unresolved.group, "unresolved");
    assert!(unresolved.unresolved);
    assert_eq!(unresolved.degree, 2); // linked from Profile and History

    assert_eq!(graph.stats.links, graph.edges.len());
    assert_eq!(graph.edges.len(), 5);
}

#[test]
fn test_read_vault_note_security_redaction_and_utf8_truncation() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path().join("vault");
    let outside = dir.path().join("outside.md");
    fs::create_dir_all(vault.join("ENGRAM/Memory")).unwrap();
    fs::create_dir_all(vault.join(".obsidian")).unwrap();
    fs::write(&outside, "SECRET OUTSIDE").unwrap();
    fs::write(vault.join(".obsidian/secret.md"), "hidden").unwrap();
    fs::write(vault.join("ENGRAM/Memory/plain.txt"), "not markdown").unwrap();

    fs::write(
        vault.join("ENGRAM/Memory/note.md"),
        "# Тест\n\nТокен: Bearer supersecrettoken12345 и ключ sk-proj-abcdef1234567890.\n",
    )
    .unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, vault.join("escape.md")).unwrap();
        let res = read_vault_note(&vault, "escape.md");
        assert!(matches!(res, Err(NoteReadError::InvalidPath(_))));
    }

    assert!(matches!(
        read_vault_note(&vault, "../outside.md"),
        Err(NoteReadError::InvalidPath(_))
    ));
    assert!(matches!(
        read_vault_note(&vault, "/etc/passwd.md"),
        Err(NoteReadError::InvalidPath(_))
    ));
    assert!(matches!(
        read_vault_note(&vault, ".obsidian/secret.md"),
        Err(NoteReadError::InvalidPath(_))
    ));
    assert!(matches!(
        read_vault_note(&vault, "ENGRAM/Memory/plain.txt"),
        Err(NoteReadError::InvalidPath(_))
    ));
    assert!(matches!(
        read_vault_note(&vault, "ENGRAM/Memory/missing.md"),
        Err(NoteReadError::NotFound)
    ));

    let note = read_vault_note(&vault, "ENGRAM/Memory/note.md").unwrap();
    assert!(note.ok);
    assert_eq!(note.group, "memory");
    assert_eq!(note.title, "Тест");
    assert!(!note.content.contains("supersecrettoken12345"));
    assert!(!note.content.contains("sk-proj-abcdef1234567890"));
    assert!(note.content.contains("Bearer [REDACTED]"));
    assert!(note.content.contains("[REDACTED_KEY]"));

    let cyrillic = "Привет".repeat(30);
    let truncated = truncate_utf8_safe(&cyrillic, 40);
    assert!(truncated.len() <= 40);
    assert!(truncated.ends_with("... [обрезано]"));
}

#[tokio::test]
async fn test_memory_http_endpoints_auth_demo_assets_and_traversal() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path().join("vault");
    let cache_file = dir.path().join("semantic_cache.json");
    fs::create_dir_all(vault.join("ENGRAM/Memory")).unwrap();
    fs::write(
        vault.join("ENGRAM/Profile.md"),
        "# Профиль\n\nВладелец любит чистый звук и фильтр-кофе по утрам.\n",
    )
    .unwrap();
    fs::write(
        vault.join("ENGRAM/Memory/coffee.md"),
        "# Кофе\n\nЛюбит эспрессо #утро.\n",
    )
    .unwrap();

    let mut env: HashMap<String, String> = HashMap::new();
    env.insert("ENGRAM_HOST".into(), "127.0.0.1".into());
    env.insert("ENGRAM_TTS_HTTP_PORT".into(), "0".into());
    env.insert("ENGRAM_ADMIN_HOST".into(), "127.0.0.1".into());
    env.insert("ENGRAM_ADMIN_HTTP_PORT".into(), "0".into());
    env.insert("ENGRAM_ADMIN_TOKEN".into(), "secret-token".into());
    env.insert("QDRANT_MOCK".into(), "1".into());
    env.insert(
        "MEMORY_SEMANTIC_CACHE_FILE".into(),
        cache_file.to_string_lossy().to_string(),
    );
    env.insert(
        "OBSIDIAN_VAULT_PATH".into(),
        vault.to_string_lossy().to_string(),
    );
    let cfg = AppConfig::load_from_map(&env);
    let store = StateStore::new(false);
    let server = EngramHttpServer::new(cfg, store);
    server.memory_store().initialize().await;
    server.start().await.unwrap();

    let admin_base = format!("http://127.0.0.1:{}", server.admin_bound_port());
    let client = reqwest::Client::new();

    // 1. Static asset /assets/memory-graph.js returns 200 and JS Content-Type
    let asset = client
        .get(format!("{admin_base}/assets/memory-graph.js"))
        .send()
        .await
        .unwrap();
    assert_eq!(asset.status(), 200);
    let ct = asset
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(ct.contains("application/javascript"));

    // 2. Auth enforcement on /api/memory/graph, /api/memory/note, and /api/memory/upsert
    let unauth = client
        .get(format!("{admin_base}/api/memory/graph"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // 3. Upsert weighted Topic & Fact via HTTP API, link them, and search
    let upsert_topic: Value = client
        .post(format!("{admin_base}/api/memory/upsert"))
        .bearer_auth("secret-token")
        .json(&json!({
            "id": "topic:zvuk",
            "group": "topic",
            "title": "Акустика и звук",
            "summary": "Настройка звучания колонки в комнате",
            "importance": 0.92,
            "tags": ["звук", "dsp"],
            "concepts": { "акустика": 0.95, "колонка": 0.85, "эквализация": 0.9 }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(upsert_topic["ok"], true);

    let upsert_fact: Value = client
        .post(format!("{admin_base}/api/memory/upsert"))
        .bearer_auth("secret-token")
        .json(&json!({
            "id": "memory:bass-60hz",
            "group": "memory",
            "title": "Срез гула 60 Гц",
            "summary": "Ослабить резонанс баса 60 Гц на 4 дБ",
            "importance": 0.86,
            "tags": ["звук"],
            "concepts": { "бас": 0.95, "гул": 0.9, "60гц": 0.88 },
            "edges": [{ "target": "topic:zvuk", "weight": 0.91, "relation": "настройка темы" }]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(upsert_fact["ok"], true);

    let search_resp: Value = client
        .post(format!("{admin_base}/api/memory/search"))
        .bearer_auth("secret-token")
        .json(&json!({ "query": "гул баса на колонке", "limit": 5 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(search_resp["ok"], true);
    let results = search_resp["results"].as_array().unwrap();
    assert!(!results.is_empty());
    assert_eq!(results[0]["id"], "memory:bass-60hz");
    assert!(!results[0]["neighbors"].as_array().unwrap().is_empty());

    let graph_resp: Value = client
        .get(format!("{admin_base}/api/memory/graph"))
        .bearer_auth("secret-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(graph_resp["ok"], true);
    assert_eq!(graph_resp["stats"]["topics"], 1);
    assert_eq!(graph_resp["stats"]["facts"], 1);
    assert!(graph_resp["stats"]["links"].as_u64().unwrap() >= 2); // profile->topic + fact->topic

    let qdrant_note: Value = client
        .get(format!("{admin_base}/api/memory/note?path=memory%3Abass-60hz"))
        .bearer_auth("secret-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(qdrant_note["ok"], true);
    assert_eq!(qdrant_note["group"], "memory");
    assert!(qdrant_note["content"].as_str().unwrap().contains("настройка темы"));

    // Legacy fallback for manual .md files still works with traversal guard
    let note_resp: Value = client
        .get(format!(
            "{admin_base}/api/memory/note?path=ENGRAM%2FMemory%2Fcoffee.md"
        ))
        .bearer_auth("secret-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(note_resp["ok"], true);
    assert_eq!(note_resp["group"], "memory");
    assert_eq!(note_resp["title"], "Кофе");

    // 4. Path traversal rejected with 400
    let traversal = client
        .get(format!("{admin_base}/api/memory/note?path=..%2Fsecret.md"))
        .bearer_auth("secret-token")
        .send()
        .await
        .unwrap();
    assert_eq!(traversal.status(), 400);

    // 5. Demo mode semantic graph & note
    let demo_graph: Value = client
        .get(format!("{admin_base}/api/memory/graph?demo=degraded"))
        .bearer_auth("secret-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(demo_graph["ok"], true);
    assert!(demo_graph["stats"]["topics"].as_u64().unwrap() >= 2);
    assert!(demo_graph["stats"]["episodes"].as_u64().unwrap() >= 1);

    let demo_note: Value = client
        .get(format!(
            "{admin_base}/api/memory/note?path=ENGRAM%2FProfile.md&demo=degraded"
        ))
        .bearer_auth("secret-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(demo_note["ok"], true);
    assert_eq!(demo_note["group"], "profile");
}

#[tokio::test]
async fn test_background_gpt_consolidator_with_qdrant_wire_protocol_and_superseding() {
    use axum::{
        extract::Path as AxPath,
        http::StatusCode as AxStatus,
        routing::{get as ax_get, post as ax_post, put as ax_put},
        Json as AxJson, Router as AxRouter,
    };
    use engram_core::memory_consolidator::MemoryConsolidator;
    use engram_core::qdrant_memory::{QdrantMemoryStore, UpsertMemoryInput};

    // Mock Qdrant REST server verifying collection creation, sparse point upsert, and sparse query
    #[derive(Clone, Default)]
    struct MockQdrantState {
        created: Arc<std::sync::atomic::AtomicBool>,
        points: Arc<Mutex<Vec<Value>>>,
    }
    let qstate = MockQdrantState::default();
    let qs1 = qstate.clone();
    let qs2 = qstate.clone();
    let qs3 = qstate.clone();
    let qs4 = qstate.clone();

    let qdrant_app = AxRouter::new()
        .route(
            "/collections/{name}",
            ax_get(move |AxPath(_name): AxPath<String>| {
                let st = qs1.clone();
                async move {
                    if st.created.load(std::sync::atomic::Ordering::SeqCst) {
                        (AxStatus::OK, AxJson(json!({ "status": "ok", "result": {} })))
                    } else {
                        (AxStatus::NOT_FOUND, AxJson(json!({ "status": { "error": "not found" } })))
                    }
                }
            })
            .put(move |AxPath(_name): AxPath<String>, AxJson(body): AxJson<Value>| {
                let st = qs2.clone();
                async move {
                    assert!(body["sparse_vectors"]["concepts"].is_object());
                    st.created.store(true, std::sync::atomic::Ordering::SeqCst);
                    (AxStatus::OK, AxJson(json!({ "status": "ok", "result": true })))
                }
            }),
        )
        .route(
            "/collections/{name}/points",
            ax_put(move |AxPath(_name): AxPath<String>, AxJson(body): AxJson<Value>| {
                let st = qs3.clone();
                async move {
                    let pts = body["points"].as_array().unwrap().clone();
                    let mut g = st.points.lock().await;
                    for p in pts {
                        assert!(p["vector"]["concepts"]["indices"].is_array());
                        let pid = p["id"].as_str().unwrap().to_string();
                        g.retain(|old| old["id"].as_str() != Some(pid.as_str()));
                        g.push(p);
                    }
                    (AxStatus::OK, AxJson(json!({ "status": "ok", "result": { "status": "completed" } })))
                }
            }),
        )
        .route(
            "/collections/{name}/points/scroll",
            ax_post(|AxPath(_name): AxPath<String>| async move {
                (
                    AxStatus::OK,
                    AxJson(json!({ "status": "ok", "result": { "points": [], "next_page_offset": null } })),
                )
            }),
        )
        .route(
            "/collections/{name}/points/query",
            ax_post(move |AxPath(_name): AxPath<String>, AxJson(body): AxJson<Value>| {
                let st = qs4.clone();
                async move {
                    assert_eq!(body["using"], "concepts");
                    let g = st.points.lock().await;
                    let scored: Vec<Value> = g
                        .iter()
                        .map(|p| json!({ "id": p["id"], "score": 3.5, "payload": { "id": p["payload"]["id"] } }))
                        .collect();
                    (
                        AxStatus::OK,
                        AxJson(json!({ "status": "ok", "result": { "points": scored } })),
                    )
                }
            }),
        );

    let q_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let q_addr = q_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(q_listener, qdrant_app).await;
    });

    // Mock Codex transport returning structured GPT consolidation JSON
    #[derive(Clone)]
    struct ConsolidatorMockTransport {
        tx_in: mpsc::UnboundedSender<Option<Value>>,
        rx_in: Arc<Mutex<Option<mpsc::UnboundedReceiver<Option<Value>>>>>,
    }
    #[async_trait]
    impl CodexTransport for ConsolidatorMockTransport {
        async fn start(&self) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send(&self, payload: Value) -> anyhow::Result<()> {
            let Some(id) = payload.get("id").cloned() else {
                return Ok(());
            };
            let method = payload.get("method").and_then(|v| v.as_str()).unwrap_or("");
            match method {
                "initialize" => {
                    let _ = self.tx_in.send(Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })));
                }
                "account/read" => {
                    let _ = self.tx_in.send(Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "authenticated": true, "planType": "plus" }
                    })));
                }
                "thread/start" => {
                    let _ = self.tx_in.send(Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "thread": { "id": "thr-mem-bg-1" } }
                    })));
                }
                "turn/start" => {
                    let _ = self.tx_in.send(Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "turn": { "id": "turn-mem-1" } }
                    })));
                    let gpt_json = json!({
                        "skip": false,
                        "episode": {
                            "title": "Переход с латте на фильтр-кофе утром",
                            "summary": "Владелец решил отказаться от молочного латте утром в пользу чистого фильтр-кофе.",
                            "importance": 0.81,
                            "tags": ["кофе", "утро"],
                            "concepts": { "фильтр кофе": 0.95, "кофе": 0.9, "утро": 0.8 }
                        },
                        "topics": [
                            {
                                "id": "topic:utrennie-privychki",
                                "title": "Утренние привычки и напитки",
                                "summary": "Утренний режим, кофе и атмосфера",
                                "importance": 0.9,
                                "tags": ["утро", "привычки"],
                                "concepts": { "утро": 0.95, "кофе": 0.9, "ритуал": 0.85 }
                            }
                        ],
                        "facts": [
                            {
                                "id": "memory:drinks-filter-coffee",
                                "title": "Пьёт фильтр-кофе вместо латте",
                                "summary": "По утрам пьёт чёрный фильтр-кофе без молока",
                                "importance": 0.88,
                                "tags": ["кофе"],
                                "concepts": { "фильтр": 0.95, "кофе": 0.9, "без молока": 0.85 },
                                "supersedes": ["memory:old-latte"]
                            }
                        ],
                        "superseded_ids": ["memory:old-latte"],
                        "edges": [
                            { "source": "episode", "target": "topic:utrennie-privychki", "weight": 0.94, "relation": "обсуждалась тема" },
                            { "source": "memory:drinks-filter-coffee", "target": "topic:utrennie-privychki", "weight": 0.91, "relation": "новая привычка" }
                        ]
                    });
                    let fenced = format!("```json\n{}\n```", serde_json::to_string_pretty(&gpt_json).unwrap());
                    let _ = self.tx_in.send(Some(json!({
                        "jsonrpc": "2.0",
                        "method": "item/agentMessage/delta",
                        "params": { "threadId": "thr-mem-bg-1", "turnId": "turn-mem-1", "delta": fenced }
                    })));
                    let _ = self.tx_in.send(Some(json!({
                        "jsonrpc": "2.0",
                        "method": "turn/completed",
                        "params": { "threadId": "thr-mem-bg-1", "turnId": "turn-mem-1" }
                    })));
                }
                _ => {
                    let _ = self.tx_in.send(Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })));
                }
            }
            Ok(())
        }
        async fn receive(&self) -> anyhow::Result<Option<Value>> {
            let mut g = self.rx_in.lock().await;
            let Some(rx) = g.as_mut() else {
                return Ok(None);
            };
            Ok(rx.recv().await.flatten())
        }
        async fn close(&self) -> anyhow::Result<()> {
            let _ = self.tx_in.send(None);
            Ok(())
        }
    }

    let tmp = TempDir::new().unwrap();
    let mem_cfg = MemoryConfig {
        obsidian_vault_path: tmp.path().join("vault"),
        qdrant_url: format!("http://{q_addr}"),
        qdrant_collection: "engram_memory".to_string(),
        qdrant_mock: false,
        semantic_cache_file: tmp.path().join("cache.json"),
        ..Default::default()
    };
    let store = QdrantMemoryStore::new(mem_cfg, None);
    store.initialize().await;

    // Seed old fact that will be superseded by the new conversation
    store
        .upsert_node(UpsertMemoryInput {
            id: Some("memory:old-latte".to_string()),
            group: "memory".to_string(),
            title: "Пьёт латте по утрам".to_string(),
            summary: "Обычно пьёт молочный латте".to_string(),
            body: String::new(),
            importance: 0.8,
            tags: vec!["кофе".to_string()],
            concepts: std::collections::BTreeMap::from([("латте".to_string(), 0.9)]),
            edges: Vec::new(),
            supersedes: Vec::new(),
        })
        .await;

    let (tx_in, rx_in) = mpsc::unbounded_channel();
    let transport = Arc::new(ConsolidatorMockTransport {
        tx_in,
        rx_in: Arc::new(Mutex::new(Some(rx_in))),
    });
    let codex = CodexRpcClient::new(CodexConfig::default(), None, Some(transport));
    codex.start().await.unwrap();

    let consolidator = MemoryConsolidator::new(Arc::clone(&store), Arc::clone(&codex), 30.0, 8).await;
    consolidator.enqueue_turn(HistoryTurnEntry::now(
        "Я больше не пью латте по утрам, перешёл на чистый фильтр-кофе.",
        vec![],
        vec![],
        "Запомнил! Теперь утром ориентируюсь на фильтр-кофе.",
    ));
    // enqueue_turn buffers asynchronously; let it land before forcing a flush.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let res = consolidator.flush_now().await.unwrap();
    assert!(!res.skipped);
    assert!(res.episode_id.as_deref().unwrap().starts_with("episode:"));
    assert_eq!(res.topics_upserted, 1);
    assert_eq!(res.facts_upserted, 1);

    // Old fact is marked superseded with decayed importance, and Qdrant received all 4 points!
    let old = store.get_node("memory:old-latte").await.unwrap();
    assert!(old.superseded);
    assert!(old.importance <= 0.2);

    let graph = store.build_graph().await;
    assert_eq!(graph.stats.topics, 1);
    assert_eq!(graph.stats.episodes, 1);
    assert_eq!(graph.stats.facts, 2);
    // Ensure NO date-based history nodes exist in the semantic graph
    assert!(graph.nodes.iter().all(|n| n.group != "history"));
    assert_eq!(qstate.points.lock().await.len(), 4);

    codex.stop().await;
}

#[cfg(unix)]
#[test]
fn test_build_vault_graph_handles_cyclic_dir_and_duplicate_file_symlinks() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path();
    fs::create_dir_all(vault.join("ENGRAM/Memory")).unwrap();
    fs::create_dir_all(vault.join("sub")).unwrap();

    let profile = vault.join("ENGRAM/Profile.md");
    fs::write(&profile, "# Профиль\n\n[[ENGRAM/Memory/coffee]]").unwrap();
    fs::write(vault.join("ENGRAM/Memory/coffee.md"), "# Кофе").unwrap();

    // Cyclic directory symlink: vault/sub/loop -> vault
    std::os::unix::fs::symlink(vault, vault.join("sub/loop")).unwrap();
    // Duplicate .md symlink inside vault: vault/sub/dup.md -> vault/ENGRAM/Profile.md
    std::os::unix::fs::symlink(&profile, vault.join("sub/dup.md")).unwrap();

    let graph = build_vault_graph(vault).unwrap();
    assert!(graph.ok);
    assert_eq!(graph.stats.notes, 2);
    assert_eq!(graph.nodes.len(), 2);
    assert_eq!(graph.edges.len(), 1);
}

#[test]
fn test_voice_thread_record_legacy_file_uses_mtime_and_roundtrips() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("voice_thread.json");

    // Legacy file with only `thread_id`
    fs::write(&path, r#"{"thread_id": "thr-legacy-1"}"#).unwrap();
    let rec = load_voice_thread_record(&path).expect("loaded legacy record");
    assert_eq!(rec.thread_id, "thr-legacy-1");
    assert!(
        rec.created_at_epoch_sec.is_some(),
        "legacy file should fall back to filesystem mtime"
    );
    assert_eq!(rec.turn_count, 0);
    assert_eq!(rec.last_input_tokens, 0);

    // Rich record roundtrip
    let mut updated = VoiceThreadRecord::new("thr-rich-2", 1_796_000_000);
    updated.turn_count = 14;
    updated.turns_since_compact = 4;
    updated.last_input_tokens = 52_000;
    updated.compaction_count = 1;
    updated.last_compacted_at_epoch_sec = Some(1_796_010_000);
    save_voice_thread_record(&path, &updated).unwrap();

    let reloaded = load_voice_thread_record(&path).expect("reloaded rich record");
    assert_eq!(reloaded, updated);
}

#[tokio::test]
async fn test_voice_thread_auto_rotates_expired_persisted_thread_on_ensure() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path().join("vault");
    bootstrap_obsidian_vault(&vault, None).unwrap();
    let thread_file = dir.path().join("voice_thread.json");

    // Persist a 48-hour-old thread record (exceeds default 24h max age).
    let old_created = chrono::Utc::now().timestamp() - 48 * 3600;
    let old_rec = VoiceThreadRecord::new("thr-stale-48h", old_created);
    save_voice_thread_record(&thread_file, &old_rec).unwrap();

    let transport = MockMemoryCodexTransport::new(false);
    let codex = CodexRpcClient::new(
        CodexConfig::default(),
        None,
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.expect("start codex");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&codex),
        Arc::new(NoopStation),
        Arc::new(NoopPublisher),
        None,
        None,
        None,
        true,
    )
    .await;
    let mem_cfg = MemoryConfig {
        obsidian_vault_path: vault.clone(),
        voice_thread_file: thread_file.clone(),
        ..MemoryConfig::default()
    };
    fsm.configure_memory(mem_cfg, HistoryArchiver::new(vault))
        .await;

    let tid = fsm.ensure_voice_thread().await.expect("ensure_voice_thread");
    assert_eq!(tid, "thr-new-42");

    // Must NOT have called thread/resume for the expired thread.
    let methods: Vec<String> = transport
        .sent_requests
        .lock()
        .await
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    assert!(
        !methods.iter().any(|m| m == "thread/resume"),
        "expired persisted thread should rotate instead of resuming: {methods:?}"
    );
    assert!(methods.iter().any(|m| m == "thread/start"));

    let persisted = load_voice_thread_record(&thread_file).expect("new persisted record");
    assert_eq!(persisted.thread_id, "thr-new-42");
    assert_eq!(persisted.turn_count, 0);

    codex.stop().await;
}

#[tokio::test]
async fn test_voice_thread_auto_compacts_on_token_threshold_and_falls_back_to_rotate_on_error() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path().join("vault");
    bootstrap_obsidian_vault(&vault, None).unwrap();
    let thread_file = dir.path().join("voice_thread.json");

    let transport = MockMemoryCodexTransport::new(false);
    let codex_cfg = CodexConfig {
        voice_thread_compact_tokens: 50_000,
        voice_thread_compact_turns: 20,
        voice_thread_rotate_max_tokens: 120_000,
        voice_thread_rotate_max_turns: 60,
        voice_thread_rotate_max_age_hours: 24,
        voice_thread_maintenance_idle_sec: 60.0,
        ..CodexConfig::default()
    };
    let codex = CodexRpcClient::new(
        codex_cfg,
        None,
        Some(Arc::clone(&transport) as Arc<dyn CodexTransport>),
    );
    codex.start().await.expect("start codex");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&codex),
        Arc::new(NoopStation),
        Arc::new(NoopPublisher),
        None,
        None,
        None,
        true,
    )
    .await;
    let mem_cfg = MemoryConfig {
        obsidian_vault_path: vault.clone(),
        voice_thread_file: thread_file.clone(),
        ..MemoryConfig::default()
    };
    fsm.configure_memory(mem_cfg, HistoryArchiver::new(vault))
        .await;

    let tid1 = fsm.ensure_voice_thread().await.expect("initial thread");
    assert_eq!(tid1, "thr-new-42");

    // Simulate a background/delegated turn completing with 68k context tokens.
    let _ = transport.tx_in.send(Some(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": tid1,
            "turnId": "turn-1",
            "tokenUsage": {
                "last": { "inputTokens": 68000, "cachedInputTokens": 50000, "outputTokens": 200, "totalTokens": 68200 },
                "total": { "inputTokens": 68000, "cachedInputTokens": 50000, "outputTokens": 200, "totalTokens": 68200 }
            }
        }
    })));
    let _ = transport.tx_in.send(Some(json!({
        "method": "turn/completed",
        "params": { "threadId": tid1, "turnId": "turn-1" }
    })));
    tokio::time::sleep(Duration::from_millis(80)).await;

    let rec_before = fsm.voice_thread_record().await.expect("record");
    assert_eq!(rec_before.turn_count, 1);
    assert_eq!(rec_before.turns_since_compact, 1);
    assert_eq!(rec_before.last_input_tokens, 68_000);

    // Run maintenance -> should issue thread/compact/start.
    let action = fsm.run_voice_thread_maintenance_now().await;
    assert!(matches!(action, VoiceThreadAction::Compact(_)));

    // Simulate server emitting contextCompaction + thread/compacted + turn/completed for the compact turn.
    let _ = transport.tx_in.send(Some(json!({
        "method": "item/completed",
        "params": {
            "threadId": tid1,
            "turnId": "turn-compact-1",
            "item": { "id": "cc-1", "type": "contextCompaction" }
        }
    })));
    let _ = transport.tx_in.send(Some(json!({
        "method": "thread/compacted",
        "params": { "threadId": tid1, "turnId": "turn-compact-1" }
    })));
    let _ = transport.tx_in.send(Some(json!({
        "method": "turn/completed",
        "params": { "threadId": tid1, "turnId": "turn-compact-1" }
    })));
    tokio::time::sleep(Duration::from_millis(80)).await;

    let rec_after = fsm.voice_thread_record().await.expect("record after compact");
    assert_eq!(rec_after.thread_id, tid1);
    assert_eq!(rec_after.compaction_count, 1, "idempotent despite duplicate compacted events");
    assert_eq!(rec_after.turn_count, 1, "compaction turn must not increment user turn_count");
    assert_eq!(rec_after.turns_since_compact, 0);
    assert_eq!(rec_after.last_input_tokens, 0);

    // Now force compact RPC failure and push a fresh thread over compact_tokens -> must fall back to Rotate!
    transport
        .fail_compact
        .store(true, std::sync::atomic::Ordering::SeqCst);
    fsm.reset_voice_thread().await;
    let tid2 = fsm.ensure_voice_thread().await.expect("second thread");
    assert_eq!(tid2, "thr-new-43");

    let _ = transport.tx_in.send(Some(json!({
        "method": "thread/tokenUsage/updated",
        "params": {
            "threadId": tid2,
            "turnId": "turn-2",
            "tokenUsage": {
                "last": { "inputTokens": 75000, "cachedInputTokens": 60000, "outputTokens": 100, "totalTokens": 75100 },
                "total": { "inputTokens": 75000, "cachedInputTokens": 60000, "outputTokens": 100, "totalTokens": 75100 }
            }
        }
    })));
    let _ = transport.tx_in.send(Some(json!({
        "method": "turn/completed",
        "params": { "threadId": tid2, "turnId": "turn-2" }
    })));
    tokio::time::sleep(Duration::from_millis(80)).await;

    let fallback_action = fsm.run_voice_thread_maintenance_now().await;
    assert!(
        matches!(fallback_action, VoiceThreadAction::Rotate(_)),
        "failed compact RPC should fall back to rotating thread: {fallback_action:?}"
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_ne!(fsm.voice_thread_id().await.as_deref(), Some(tid2.as_str()));

    codex.stop().await;
}
