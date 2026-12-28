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

use engram_core::config::{
    render_opencode_config_json, AppConfig, DialogueConfig, MemoryConfig, OpenCodeConfig,
    VoiceConfig,
};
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
use engram_core::opencode::client::{
    extract_reasoning_summary, extract_tool_call_summary, ApprovalDecision,
    InMemoryMockOpenCodeBackend, OpenCodeBackend, OpenCodeClient, OpenCodeServerInfo,
    OpenCodeSseEvent, PromptOptions,
};
use engram_core::skills::{ensure_skills_symlink, seed_skills_dir, sync_to_opencode_home};
use engram_core::state::StateStore;

#[derive(Clone)]
struct MockMemoryOpenCodeBackend {
    fail_resume: Arc<std::sync::atomic::AtomicBool>,
    fail_compact: Arc<std::sync::atomic::AtomicBool>,
    next_session_seq: Arc<std::sync::atomic::AtomicU64>,
    sent_requests: Arc<Mutex<Vec<(String, Value)>>>,
    event_tx: mpsc::UnboundedSender<OpenCodeSseEvent>,
    event_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<OpenCodeSseEvent>>>>,
}

impl MockMemoryOpenCodeBackend {
    fn new(fail_resume: bool) -> Arc<Self> {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            fail_resume: Arc::new(std::sync::atomic::AtomicBool::new(fail_resume)),
            fail_compact: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            next_session_seq: Arc::new(std::sync::atomic::AtomicU64::new(42)),
            sent_requests: Arc::new(Mutex::new(Vec::new())),
            event_tx,
            event_rx: Arc::new(Mutex::new(Some(event_rx))),
        })
    }

    fn emit_event(&self, event: &str, data: Value) {
        let _ = self.event_tx.send(OpenCodeSseEvent {
            event: Some(event.to_string()),
            id: None,
            data,
        });
    }
}

#[async_trait]
impl OpenCodeBackend for MockMemoryOpenCodeBackend {
    async fn start(&self) -> anyhow::Result<OpenCodeServerInfo> {
        self.info().await
    }

    async fn stop(&self) -> anyhow::Result<()> {
        Ok(())
    }

    async fn info(&self) -> anyhow::Result<OpenCodeServerInfo> {
        Ok(OpenCodeServerInfo {
            version: Some("mock-v2".to_string()),
            directory: None,
            raw: json!({}),
        })
    }

    async fn create_session(
        &self,
        title: Option<&str>,
        cwd: Option<&str>,
        system: Option<&str>,
        agent: Option<&str>,
    ) -> anyhow::Result<String> {
        let seq = self
            .next_session_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.sent_requests.lock().await.push((
            "session/create".to_string(),
            json!({ "title": title, "cwd": cwd, "system": system, "agent": agent }),
        ));
        Ok(format!("ses-new-{seq}"))
    }

    async fn get_session(&self, session_id: &str) -> anyhow::Result<Value> {
        self.sent_requests.lock().await.push((
            "session/get".to_string(),
            json!({ "sessionID": session_id }),
        ));
        if self.fail_resume.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("Session not found");
        }
        Ok(json!({ "id": session_id }))
    }

    async fn delete_session(&self, session_id: &str) -> anyhow::Result<()> {
        self.sent_requests.lock().await.push((
            "session/delete".to_string(),
            json!({ "sessionID": session_id }),
        ));
        Ok(())
    }

    async fn list_messages(&self, _session_id: &str) -> anyhow::Result<Vec<Value>> {
        Ok(Vec::new())
    }

    async fn prompt(
        &self,
        session_id: &str,
        text: &str,
        _opts: PromptOptions,
    ) -> anyhow::Result<String> {
        self.sent_requests.lock().await.push((
            "session/prompt".to_string(),
            json!({ "sessionID": session_id, "text": text }),
        ));
        Ok("turn-1".to_string())
    }

    async fn interrupt(&self, session_id: &str) -> anyhow::Result<Value> {
        self.sent_requests.lock().await.push((
            "session/interrupt".to_string(),
            json!({ "sessionID": session_id }),
        ));
        Ok(json!({ "ok": true }))
    }

    async fn compact(&self, session_id: &str) -> anyhow::Result<Value> {
        self.sent_requests.lock().await.push((
            "session/compact".to_string(),
            json!({ "sessionID": session_id }),
        ));
        if self.fail_compact.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("Compact failed");
        }
        Ok(json!({ "ok": true }))
    }

    async fn reply_permission(
        &self,
        _session_id: &str,
        _request_id: &str,
        _decision: &ApprovalDecision,
    ) -> anyhow::Result<Value> {
        Ok(json!({ "ok": true }))
    }

    async fn reply_form(
        &self,
        _session_id: &str,
        _request_id: &str,
        _answers: &HashMap<String, Vec<String>>,
    ) -> anyhow::Result<Value> {
        Ok(json!({ "ok": true }))
    }

    async fn list_skills(&self) -> anyhow::Result<Value> {
        Ok(json!({ "skills": [] }))
    }

    async fn subscribe_events(&self) -> anyhow::Result<mpsc::UnboundedReceiver<OpenCodeSseEvent>> {
        self.event_rx
            .lock()
            .await
            .take()
            .ok_or_else(|| anyhow::anyhow!("event stream already taken"))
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

    // Untouched default template should be skipped when building OpenCode instructions.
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

    // 1) Successful session resume
    let backend_ok = MockMemoryOpenCodeBackend::new(false);
    let client_ok = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(StateStore::new(false)),
        Some(backend_ok.clone()),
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
    assert!(backend_ok
        .sent_requests
        .lock()
        .await
        .iter()
        .any(|(m, _)| m == "session/get"));

    // Reset clears both memory and persisted file
    fsm_ok.reset_voice_thread().await;
    assert_eq!(load_voice_thread_id(&thread_file), None);

    // 2) Failed session resume falls back to create_session with Profile.md injected and saves new ID
    save_voice_thread_id(&thread_file, "thr-expired-99").unwrap();
    let backend_fail = MockMemoryOpenCodeBackend::new(true);
    let client_fail = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(StateStore::new(false)),
        Some(backend_fail.clone()),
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
    assert_eq!(started, "ses-new-42");
    assert_eq!(
        load_voice_thread_id(&thread_file).as_deref(),
        Some("ses-new-42")
    );

    let reqs = backend_fail.sent_requests.lock().await;
    let start_params = reqs
        .iter()
        .find(|(m, _)| m == "session/create")
        .map(|(_, p)| p)
        .expect("session/create should be called on resume failure");
    let instructions = start_params["system"].as_str().unwrap();
    assert!(instructions.contains("engram-memory-mcp"));
    assert!(instructions.contains("Хозяин предпочитает краткие ответы."));

    clear_voice_thread_id(&thread_file).unwrap();
    assert_eq!(load_voice_thread_id(&thread_file), None);
}

#[test]
fn test_render_opencode_config_json_and_sync_obsidian_skill() {
    let tmp = TempDir::new().unwrap();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let out_json = tmp.path().join("opencode/opencode.json");
    let mut env = HashMap::new();
    env.insert(
        "ENGRAM_CORE_INTERNAL_URL".to_string(),
        "http://127.0.0.1:18099".to_string(),
    );

    let oc_cfg = OpenCodeConfig::default();
    assert!(render_opencode_config_json(&oc_cfg, &out_json, &env).unwrap());
    let rendered: Value =
        serde_json::from_str(&fs::read_to_string(&out_json).unwrap()).unwrap();
    let mem_mcp = &rendered["mcp"]["servers"]["engram-memory"];
    assert_eq!(
        mem_mcp["command"],
        json!(["engram-memory-mcp", "--transport", "stdio"])
    );
    assert_eq!(
        mem_mcp["environment"]["ENGRAM_CORE_INTERNAL_URL"],
        "http://127.0.0.1:18099"
    );
    assert!(rendered["mcp"]["servers"].get("obsidian-hybrid-search").is_none());

    let seed_dir = repo_root.join("core/skills");
    let skills_dir = tmp.path().join("skills");
    let user_home = tmp.path().join("user_home");
    let opencode_home = tmp.path().join("opencode");
    seed_skills_dir(&[seed_dir.as_path()], &skills_dir).unwrap();
    ensure_skills_symlink(Some(&user_home), &skills_dir).unwrap();
    sync_to_opencode_home(&opencode_home, &skills_dir).unwrap();
    assert!(skills_dir.join("engram-memory/SKILL.md").is_file());
    assert!(user_home
        .join(".agents/skills/engram-memory/SKILL.md")
        .is_file());
    assert!(opencode_home
        .join("skills/engram-memory/SKILL.md")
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

    // 1. Static asset /assets/app.js returns 200 and JS Content-Type
    let asset = client
        .get(format!("{admin_base}/assets/app.js"))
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

    // Mock OpenCode backend returning structured consolidation JSON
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
    let fenced = format!(
        "```json\n{}\n```",
        serde_json::to_string_pretty(&gpt_json).unwrap()
    );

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

    let mock_backend = InMemoryMockOpenCodeBackend::new(true);
    mock_backend.set_next_reply(fenced).await;
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        None,
        Some(Arc::clone(&mock_backend) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let db = Arc::new(
        engram_core::db::ConversationDb::open(tmp.path().join("engram.db")).unwrap(),
    );
    let thr = db
        .create_thread(engram_core::db::NewThread::new(1_700_000_000_000))
        .await
        .unwrap();
    db.insert_message(
        engram_core::db::NewMessage {
            id: "msg-u1".to_string(),
            thread_id: thr.id.clone(),
            turn_id: Some("turn-1".to_string()),
            role: "user".to_string(),
            kind: Some("chat".to_string()),
            channel: Some("voice_local".to_string()),
            content: "Я больше не пью латте по утрам, перешёл на чистый фильтр-кофе.".to_string(),
            reasoning_summary: None,
            choices_json: None,
            task_ref_json: None,
            interrupted: false,
            latency_json: None,
            created_at_ms: 1_700_000_001_000,
            consolidate_eligible: true,
        },
        None,
    )
    .await
    .unwrap();
    db.insert_message(
        engram_core::db::NewMessage {
            id: "msg-a1".to_string(),
            thread_id: thr.id.clone(),
            turn_id: Some("turn-1".to_string()),
            role: "assistant".to_string(),
            kind: Some("chat".to_string()),
            channel: Some("voice_local".to_string()),
            content: "Запомнил! Теперь утром ориентируюсь на фильтр-кофе.".to_string(),
            reasoning_summary: None,
            choices_json: None,
            task_ref_json: None,
            interrupted: false,
            latency_json: None,
            created_at_ms: 1_700_000_002_000,
            consolidate_eligible: true,
        },
        None,
    )
    .await
    .unwrap();

    let consolidator = MemoryConsolidator::new(
        Arc::clone(&store),
        Arc::clone(&opencode),
        Arc::clone(&db),
        8,
    )
    .await;

    let res = consolidator.flush_now().await.unwrap();
    assert!(!res.skipped);
    assert!(res.episode_id.as_deref().unwrap().starts_with("episode:"));
    assert_eq!(res.topics_upserted, 1);
    assert_eq!(res.facts_upserted, 1);
    assert_eq!(
        db.count_pending_memory_messages(
            engram_core::memory_consolidator::MAX_CONSOLIDATION_ATTEMPTS
        )
        .await
        .unwrap(),
        0
    );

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

    opencode.stop().await;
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

    // Persist a 48-hour-old thread record with prior dialogue activity (exceeds default 24h max age).
    let old_created = chrono::Utc::now().timestamp() - 48 * 3600;
    let mut old_rec = VoiceThreadRecord::new("thr-stale-48h", old_created);
    old_rec.turn_count = 1;
    save_voice_thread_record(&thread_file, &old_rec).unwrap();

    let backend = MockMemoryOpenCodeBackend::new(false);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        None,
        Some(Arc::clone(&backend) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.expect("start opencode");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&opencode),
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
    assert_eq!(tid, "ses-new-42");

    // Must NOT have called session/get for the expired session.
    let methods: Vec<String> = backend
        .sent_requests
        .lock()
        .await
        .iter()
        .map(|(m, _)| m.clone())
        .collect();
    assert!(
        !methods.iter().any(|m| m == "session/get"),
        "expired persisted session should rotate instead of resuming: {methods:?}"
    );
    assert!(methods.iter().any(|m| m == "session/create"));

    let persisted = load_voice_thread_record(&thread_file).expect("new persisted record");
    assert_eq!(persisted.thread_id, "ses-new-42");
    assert_eq!(persisted.turn_count, 0);

    opencode.stop().await;
}

#[tokio::test]
async fn test_voice_thread_auto_compacts_on_token_threshold_and_falls_back_to_rotate_on_error() {
    let dir = TempDir::new().unwrap();
    let vault = dir.path().join("vault");
    bootstrap_obsidian_vault(&vault, None).unwrap();
    let thread_file = dir.path().join("voice_thread.json");

    let backend = MockMemoryOpenCodeBackend::new(false);
    let oc_cfg = OpenCodeConfig {
        voice_thread_compact_tokens: 50_000,
        voice_thread_compact_turns: 20,
        voice_thread_rotate_max_tokens: 120_000,
        voice_thread_rotate_max_turns: 60,
        voice_thread_rotate_max_age_hours: 24,
        voice_thread_maintenance_idle_sec: 60.0,
        ..OpenCodeConfig::default()
    };
    let opencode = OpenCodeClient::new(
        oc_cfg,
        None,
        Some(Arc::clone(&backend) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.expect("start opencode");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&opencode),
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
    assert_eq!(tid1, "ses-new-42");

    // Simulate a background/delegated turn completing with 68k context tokens.
    backend.emit_event(
        "message.updated",
        json!({
            "type": "message.updated",
            "properties": {
                "sessionID": tid1,
                "info": {
                    "id": "turn-1",
                    "sessionID": tid1,
                    "role": "assistant",
                    "tokens": { "input": 68000, "output": 200, "total": 68200, "cache": { "read": 50000 } }
                }
            }
        }),
    );
    backend.emit_event(
        "session.idle",
        json!({
            "type": "session.idle",
            "properties": { "sessionID": tid1 }
        }),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    let rec_before = fsm.voice_thread_record().await.expect("record");
    assert_eq!(rec_before.turn_count, 1);
    assert_eq!(rec_before.turns_since_compact, 1);
    assert_eq!(rec_before.last_input_tokens, 68_000);

    // Run maintenance -> should issue compact_session.
    let action = fsm.run_voice_thread_maintenance_now().await;
    assert!(matches!(action, VoiceThreadAction::Compact(_)));

    // Simulate server emitting duplicate session.compacted + session.idle for the compact cycle.
    backend.emit_event(
        "session.compacted",
        json!({
            "type": "session.compacted",
            "properties": { "sessionID": tid1 }
        }),
    );
    backend.emit_event(
        "session.compacted",
        json!({
            "type": "session.compacted",
            "properties": { "sessionID": tid1 }
        }),
    );
    backend.emit_event(
        "session.idle",
        json!({
            "type": "session.idle",
            "properties": { "sessionID": tid1 }
        }),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    let rec_after = fsm.voice_thread_record().await.expect("record after compact");
    assert_eq!(rec_after.thread_id, tid1);
    assert_eq!(rec_after.compaction_count, 1, "idempotent despite duplicate compacted events");
    assert_eq!(rec_after.turn_count, 1, "compaction turn must not increment user turn_count");
    assert_eq!(rec_after.turns_since_compact, 0);
    assert_eq!(rec_after.last_input_tokens, 0);

    // Now force compact failure and push a fresh session over compact_tokens -> must fall back to Rotate!
    backend
        .fail_compact
        .store(true, std::sync::atomic::Ordering::SeqCst);
    fsm.reset_voice_thread().await;
    let tid2 = fsm.ensure_voice_thread().await.expect("second thread");
    assert_eq!(tid2, "ses-new-43");

    backend.emit_event(
        "message.updated",
        json!({
            "type": "message.updated",
            "properties": {
                "sessionID": tid2,
                "info": {
                    "id": "turn-2",
                    "sessionID": tid2,
                    "role": "assistant",
                    "tokens": { "input": 75000, "output": 100, "total": 75100, "cache": { "read": 60000 } }
                }
            }
        }),
    );
    backend.emit_event(
        "session.idle",
        json!({
            "type": "session.idle",
            "properties": { "sessionID": tid2 }
        }),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    let fallback_action = fsm.run_voice_thread_maintenance_now().await;
    assert!(
        matches!(fallback_action, VoiceThreadAction::Rotate(_)),
        "failed compact should fall back to rotating thread: {fallback_action:?}"
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_ne!(fsm.voice_thread_id().await.as_deref(), Some(tid2.as_str()));

    opencode.stop().await;
}

#[tokio::test]
async fn test_idle_voice_main_compaction_skipped_when_voice_front_enabled() {
    use engram_core::opencode::voice_front::{
        FrontCompletion, FrontDeltaCallback, FrontRequest, VoiceFrontBackend, VoiceFrontClient,
    };

    struct StubVoiceFrontBackend(Arc<std::sync::atomic::AtomicBool>);

    #[async_trait::async_trait]
    impl VoiceFrontBackend for StubVoiceFrontBackend {
        fn is_configured(&self) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }

        async fn stream_completion(
            &self,
            _req: FrontRequest,
            _on_delta: FrontDeltaCallback,
        ) -> anyhow::Result<FrontCompletion> {
            Ok(FrontCompletion::default())
        }
    }

    let dir = TempDir::new().unwrap();
    let vault = dir.path().join("vault");
    bootstrap_obsidian_vault(&vault, None).unwrap();
    let thread_file = dir.path().join("voice_thread.json");

    let backend = MockMemoryOpenCodeBackend::new(false);
    let oc_cfg = OpenCodeConfig {
        voice_thread_compact_tokens: 50_000,
        voice_thread_compact_turns: 20,
        voice_thread_rotate_max_tokens: 120_000,
        voice_thread_rotate_max_turns: 60,
        voice_thread_rotate_max_age_hours: 24,
        voice_thread_maintenance_idle_sec: 60.0,
        ..OpenCodeConfig::default()
    };
    let opencode = OpenCodeClient::new(
        oc_cfg,
        None,
        Some(Arc::clone(&backend) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.expect("start opencode");

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        StateStore::new(false),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&opencode),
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

    // Attach an enabled VoiceFrontClient
    let vf_enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let vf = Arc::new(VoiceFrontClient::new(
        Arc::new(StubVoiceFrontBackend(Arc::clone(&vf_enabled))),
        Arc::new(OpenCodeConfig::default),
    ));
    fsm.set_voice_front(vf);
    assert!(fsm.is_voice_front_enabled());

    let tid = fsm.ensure_voice_thread().await.expect("voice thread");
    backend.emit_event(
        "message.updated",
        json!({
            "type": "message.updated",
            "properties": {
                "sessionID": tid,
                "info": {
                    "id": "turn-vf-1",
                    "sessionID": tid,
                    "role": "assistant",
                    "tokens": { "input": 70000, "output": 100, "total": 70100, "cache": { "read": 50000 } }
                }
            }
        }),
    );
    backend.emit_event(
        "session.idle",
        json!({
            "type": "session.idle",
            "properties": { "sessionID": tid }
        }),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    // With VoiceFront active, idle voice_main compaction MUST be skipped.
    let skipped = fsm.run_voice_thread_maintenance_now().await;
    assert!(
        matches!(skipped, VoiceThreadAction::None),
        "expected compaction to be skipped when VoiceFront is enabled, got {skipped:?}"
    );

    // Disable VoiceFront (OpenCode-only fallback) -> compaction runs normally.
    vf_enabled.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(!fsm.is_voice_front_enabled());
    let executed = fsm.run_voice_thread_maintenance_now().await;
    assert!(
        matches!(executed, VoiceThreadAction::Compact(_)),
        "expected compaction in OpenCode-only fallback mode, got {executed:?}"
    );

    opencode.stop().await;
}

#[test]
fn test_worker_prompts_and_browser_skill_avoid_screenshot_for_raw_images() {
    use engram_core::config::render_opencode_config_json;
    use engram_core::opencode::task_manager::WORKER_INSTRUCTIONS;
    use std::collections::HashMap;

    let dir = TempDir::new().unwrap();
    let oc_path = dir.path().join("opencode.json");
    let cfg = OpenCodeConfig::default();
    render_opencode_config_json(&cfg, &oc_path, &HashMap::new()).unwrap();
    let oc_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&oc_path).unwrap()).unwrap();
    let worker_sys = oc_json["agents"]["engram_worker"]["system"]
        .as_str()
        .expect("engram_worker system prompt");

    for (label, text) in [
        ("worker_base_system", worker_sys),
        ("WORKER_INSTRUCTIONS", WORKER_INSTRUCTIONS),
    ] {
        assert!(
            text.contains("(empty page)") && text.contains("screenshot") && text.contains("tab list"),
            "{label} must warn against screenshot verification on raw images and recommend tab list"
        );
    }

    let skill_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../core/skills/agent-browser/SKILL.md");
    let skill_md = std::fs::read_to_string(&skill_path).expect("read agent-browser SKILL.md");
    assert!(
        skill_md.contains("(empty page)")
            && skill_md.contains("Xtigervnc/DRI3")
            && skill_md.contains("tab list"),
        "agent-browser SKILL.md must document tab list verification instead of screenshot for raw images"
    );
}

#[tokio::test]
async fn test_phase2_sqlite_realtime_bug_t1_m4_notifications_and_reset_handoff() {
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::db::ConversationDb;
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::opencode::realtime_ws::{RealtimeEvent, REALTIME_STREAM_SAMPLE_RATE};
    use tokio::sync::mpsc;

    let dir = TempDir::new().unwrap();
    let vault = dir.path().join("vault");
    let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
    let store = StateStore::new(false);
    let mock = InMemoryMockOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        Some(store.clone()),
        Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&opencode),
        Arc::new(NoopStation),
        Arc::new(NoopPublisher),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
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
    let mem_cfg = MemoryConfig {
        obsidian_vault_path: vault.clone(),
        obsidian_history_enabled: false,
        ..MemoryConfig::default()
    };
    fsm.configure_memory(mem_cfg, HistoryArchiver::new(vault.clone()))
        .await;

    let oc_sid = fsm.ensure_voice_thread().await.unwrap();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 1. Pure Realtime turn (Bug T1): increments dialogue_turns, transcript_chars, last_user_turn_at_ms.
    fsm.begin_realtime_turn_for_test(&[0u8; 640]).await;
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "Расскажи факт про спутники Юпитера".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "У Юпитера больше девяноста спутников, крупнейший — Ганимед.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let t1 = fsm.active_thread_row().await.expect("active thread");
    assert_eq!(t1.dialogue_turns, 1, "Bug T1: pure Realtime turn must bump dialogue_turns");
    assert!(t1.transcript_chars > 40);
    let ts_after_t1 = t1.last_user_turn_at_ms.expect("last_user_turn_at_ms set");

    // Obsidian history disabled -> no History/*.md written.
    assert!(
        !vault.join("ENGRAM").join("History").exists(),
        "obsidian_history_enabled=false must suppress passive Obsidian History files"
    );

    // 2. Non-dialogue notification must NOT update last_user_turn_at_ms or dialogue_turns.
    tokio::time::sleep(Duration::from_millis(15)).await;
    fsm.record_non_dialogue_message(
        "assistant",
        "system_notice",
        "notification",
        "Фоновая сборка завершена.",
        None,
    )
    .await;
    let t_after_notice = fsm.active_thread_row().await.unwrap();
    assert_eq!(t_after_notice.dialogue_turns, 1);
    assert_eq!(
        t_after_notice.last_user_turn_at_ms,
        Some(ts_after_t1),
        "non-dialogue notification must NOT update last_user_turn_at_ms"
    );

    // 3. Delegated Realtime turn with filler (Bug M4): filler buffered, tools attached to final answer, counted ONCE.
    fsm.begin_realtime_turn_for_test(&[0u8; 640]).await;
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "Проверь температуру сервера".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::DelegationStarted {
            step_id: "del-1".to_string(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    // Filler turn while delegation is in flight -> must NOT persist or increment dialogue_turns.
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Секунду, сейчас проверю.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(
        fsm.active_thread_row().await.unwrap().dialogue_turns,
        1,
        "Bug M4: filler turn must not increment dialogue_turns"
    );

    // Tool call runs on OpenCode during delegation.
    mock.emit_event(engram_core::opencode::client::OpenCodeSseEvent {
        event: Some("session.tool.called".to_string()),
        id: None,
        data: json!({
            "type": "session.tool.called",
            "properties": {
                "sessionID": oc_sid,
                "assistantMessageID": "oc-msg-1",
                "id": "call-temp-1",
                "name": "bash",
                "input": { "command": "sensors" }
            }
        }),
    })
    .await;
    mock.emit_event(engram_core::opencode::client::OpenCodeSseEvent {
        event: Some("session.tool.success".to_string()),
        id: None,
        data: json!({
            "type": "session.tool.success",
            "properties": {
                "sessionID": oc_sid,
                "assistantMessageID": "oc-msg-1",
                "id": "call-temp-1",
                "name": "bash",
                "output": "CPU: 48C"
            }
        }),
    })
    .await;
    mock.emit_event(engram_core::opencode::client::OpenCodeSseEvent {
        event: Some("session.idle".to_string()),
        id: None,
        data: json!({
            "type": "session.idle",
            "properties": { "sessionID": oc_sid }
        }),
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Proactive post-delegation final answer arrives from Idle.
    ev_tx
        .send(RealtimeEvent::AssistantAudioChunk {
            pcm16_24k: vec![2u8; (REALTIME_STREAM_SAMPLE_RATE / 50) as usize * 2],
            peak: 2000,
        })
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Температура процессора 48 градусов.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let t2 = fsm.active_thread_row().await.unwrap();
    assert_eq!(
        t2.dialogue_turns, 2,
        "Bug M4: delegated Realtime turn must count as exactly 1 dialogue turn"
    );
    let page = db.list_thread_messages(&t2.id, None, 20).await.unwrap();
    assert!(
        !page
            .messages
            .iter()
            .any(|m| m.message.content.contains("Секунду, сейчас проверю")),
        "filler transcript must not be persisted to SQLite"
    );
    let final_asst = page
        .messages
        .iter()
        .find(|m| m.message.content.contains("48 градусов"))
        .expect("final post-delegation answer persisted");
    assert_eq!(
        final_asst.tool_calls.len(),
        1,
        "delegated tool call must attach to final assistant message_seq"
    );
    assert_eq!(final_asst.tool_calls[0].name, "bash");
    assert_eq!(
        final_asst.tool_calls[0].result_preview.as_deref(),
        Some("CPU: 48C")
    );

    // 4. Startup hydration into a fresh StateStore reconstructs messages & tool steps.
    let hydrated_store = StateStore::new(false);
    hydrated_store.hydrate_transcript_from_db(page.messages.clone(), None);
    let snap = hydrated_store.snapshot(None, None, false);
    let transcript = snap["dialogue"]["transcript"].as_array().unwrap();
    let hydrated_final = transcript
        .iter()
        .find(|e| e["text"].as_str().unwrap_or("").contains("48 градусов"))
        .expect("hydrated final answer");
    assert_eq!(hydrated_final["thinking"].as_array().unwrap().len(), 1);

    // 5. Manual reset with clear_handoff=false carries PreviousSessionHandoff and tears down Realtime WS.
    db.update_thread_summary(&t2.id, "Обсуждали Юпитер и температуру CPU.", None)
        .await
        .unwrap();
    let rotated = fsm
        .reset_dialogue_thread("manual_soft", false)
        .await
        .unwrap();
    assert_ne!(rotated.id, t2.id);
    assert!(
        rotated
            .handoff_json
            .as_deref()
            .unwrap_or("")
            .contains("Обсуждали Юпитер"),
        "soft reset should attach PreviousSessionHandoff"
    );
    assert!(ev_tx.is_closed(), "Bug T3: reset must tear down Realtime WS");

    // 6. Manual reset with clear_handoff=true omits handoff completely.
    let clean = fsm
        .reset_dialogue_thread("manual_hard", true)
        .await
        .unwrap();
    assert_ne!(clean.id, rotated.id);
    assert!(clean.handoff_json.is_none());

    opencode.stop().await;
}

#[tokio::test]
async fn test_acceptance_restart_persistence_recovery_hydration_and_cyrillic_fts() {
    use engram_core::db::{
        BackgroundTaskRow, ConversationDb, NewMessage, NewThread, NewToolCallStart,
        ThreadCounterBump, ToolCallFinish,
    };
    use engram_core::memory::{
        HEAD_TAIL_TRUNCATED_SEP, TOOL_ARGS_MAX_BYTES, TOOL_RESULT_HEAD_BYTES,
        TOOL_RESULT_TAIL_BYTES,
    };

    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("engram.db");
    let now_ms = chrono::Utc::now().timestamp_millis();

    // Session 1: write active thread, Cyrillic messages, redacted/truncated tool calls,
    // an in-flight tool call, and running + completed background tasks; then close DB cleanly.
    let thread_id = {
        let db = ConversationDb::open(&db_path).unwrap();
        let thr = db.create_thread(NewThread::new(now_ms - 60_000)).await.unwrap();

        db.insert_message(
            NewMessage {
                id: "restart-u1".into(),
                thread_id: thr.id.clone(),
                turn_id: Some("turn-r1".into()),
                role: "user".into(),
                kind: Some("chat".into()),
                channel: Some("voice_local".into()),
                content: "Проверь датчики влажности в теплице".into(),
                reasoning_summary: None,
                choices_json: None,
                task_ref_json: None,
                interrupted: false,
                latency_json: None,
                created_at_ms: now_ms - 50_000,
                consolidate_eligible: true,
            },
            Some(ThreadCounterBump {
                dialogue_turns_delta: 0,
                turns_since_compact_delta: 0,
                transcript_chars_delta: 36,
                last_user_turn_at_ms: Some(now_ms - 50_000),
                fallback_title: Some("Датчики влажности".into()),
            }),
        )
        .await
        .unwrap();

        let oversized_args = format!(
            "{{\"endpoint\":\"https://admin:s3cr3tPass@sensor.local/v1\",\"DASHSCOPE_API_KEY\":\"ds-leak-99\",\"pad\":\"{}\"}}",
            "я".repeat(9_000)
        );
        let oversized_result = format!(
            "HEAD: REALTIME_API_KEY=rt-leak-88 {} TAIL: humidity=64%",
            "Ж".repeat(20_000)
        );
        db.upsert_tool_call_start(NewToolCallStart {
            thread_id: thr.id.clone(),
            turn_id: Some("turn-r1".into()),
            message_seq: None,
            call_id: Some("call-done".into()),
            kind: Some("tool".into()),
            name: "sensors_read".into(),
            args_json: Some(oversized_args),
            status: "running".into(),
            started_at_ms: now_ms - 49_500,
        })
        .await
        .unwrap();
        db.finish_tool_call(ToolCallFinish {
            thread_id: thr.id.clone(),
            turn_id: Some("turn-r1".into()),
            call_id: Some("call-done".into()),
            name: None,
            args_json: None,
            result_preview: Some(oversized_result),
            status: "completed".into(),
            finished_at_ms: now_ms - 49_100,
            duration_ms: None,
        })
        .await
        .unwrap();

        let asst_seq = db
            .insert_message(
                NewMessage {
                    id: "restart-a1".into(),
                    thread_id: thr.id.clone(),
                    turn_id: Some("turn-r1".into()),
                    role: "assistant".into(),
                    kind: Some("chat".into()),
                    channel: Some("voice_local".into()),
                    content: "Влажность в теплице 64 процента, всё в норме.".into(),
                    reasoning_summary: Some("Опросил датчик влажности.".into()),
                    choices_json: None,
                    task_ref_json: None,
                    interrupted: false,
                    latency_json: Some(r#"{"total_ms":640.0}"#.into()),
                    created_at_ms: now_ms - 49_000,
                    consolidate_eligible: true,
                },
                Some(ThreadCounterBump {
                    dialogue_turns_delta: 1,
                    turns_since_compact_delta: 1,
                    transcript_chars_delta: 47,
                    last_user_turn_at_ms: Some(now_ms - 49_000),
                    fallback_title: None,
                }),
            )
            .await
            .unwrap();
        db.attach_turn_tool_calls_to_message(&thr.id, "turn-r1", asst_seq)
            .await
            .unwrap();

        // Simulate crash mid-flight for a second tool call and a running background task.
        db.upsert_tool_call_start(NewToolCallStart {
            thread_id: thr.id.clone(),
            turn_id: Some("turn-crash".into()),
            message_seq: None,
            call_id: Some("call-inflight".into()),
            kind: Some("command".into()),
            name: "bash".into(),
            args_json: Some(r#"{"command":"sleep 30"}"#.into()),
            status: "running".into(),
            started_at_ms: now_ms - 5_000,
        })
        .await
        .unwrap();
        db.upsert_background_task(BackgroundTaskRow {
            task_id: "worker_running_1".into(),
            title: Some("Анализ логов".into()),
            status: "running".into(),
            kind: "background".into(),
            summary: None,
            progress: Some("Сканирую".into()),
            error: None,
            steps_json: None,
            output_tail: Some("Bearer supersecret_tail_token".into()),
            created_at_ms: now_ms - 10_000,
            updated_at_ms: now_ms - 2_000,
        })
        .await
        .unwrap();
        db.upsert_background_task(BackgroundTaskRow {
            task_id: "worker_done_1".into(),
            title: Some("Сводка погоды".into()),
            status: "completed".into(),
            kind: "background".into(),
            summary: Some("Ясно, +18".into()),
            progress: Some("Готово".into()),
            error: None,
            steps_json: None,
            output_tail: None,
            created_at_ms: now_ms - 20_000,
            updated_at_ms: now_ms - 15_000,
        })
        .await
        .unwrap();

        db.checkpoint_and_optimize().await.unwrap();
        thr.id
    };

    // Session 2: reopen from disk, run startup recovery, hydrate StateStore, run Cyrillic FTS5.
    let reopened = ConversationDb::open(&db_path).unwrap();
    let recovery = reopened.recover_inflight_on_startup().await.unwrap();
    assert_eq!(recovery.tool_calls_interrupted, 1);
    assert_eq!(recovery.background_tasks_interrupted, 1);

    let active = reopened
        .get_active_thread()
        .await
        .unwrap()
        .expect("active thread survives restart");
    assert_eq!(active.id, thread_id);
    assert_eq!(active.dialogue_turns, 1);
    assert_eq!(active.title.as_deref(), Some("Датчики влажности"));

    let recent = reopened
        .get_recent_messages_for_thread(&active.id, 60)
        .await
        .unwrap();
    assert_eq!(recent.len(), 2);
    let tc = &recent[1].tool_calls[0];
    assert_eq!(tc.name, "sensors_read");
    assert_eq!(tc.duration_ms, Some(400));
    let args = tc.args_json.as_deref().unwrap();
    assert!(args.len() <= TOOL_ARGS_MAX_BYTES);
    assert!(!args.contains("s3cr3tPass"));
    assert!(!args.contains("ds-leak-99"));
    let res = tc.result_preview.as_deref().unwrap();
    assert!(res.len() <= TOOL_RESULT_HEAD_BYTES + TOOL_RESULT_TAIL_BYTES);
    assert!(!res.contains("rt-leak-88"));
    assert!(res.contains(HEAD_TAIL_TRUNCATED_SEP));
    assert!(res.ends_with("TAIL: humidity=64%"));

    let tasks = reopened.list_background_tasks(50).await.unwrap();
    let recovered_task = tasks
        .iter()
        .find(|t| t.task_id == "worker_running_1")
        .expect("running task survives restart");
    assert_eq!(recovered_task.status, "interrupted");
    assert!(
        !recovered_task
            .output_tail
            .as_deref()
            .unwrap_or("")
            .contains("supersecret_tail_token"),
        "background task output_tail must be redacted"
    );

    let store = StateStore::new(false);
    store.hydrate_transcript_from_db(recent, None);
    store.hydrate_tasks_from_db(tasks);
    let snap = store.snapshot(None, None, false);
    assert_eq!(snap["dialogue"]["transcript"].as_array().unwrap().len(), 2);
    assert_eq!(
        snap["dialogue"]["transcript"][1]["thinking"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let hydrated_tasks = snap["opencode"]["tasks"].as_array().unwrap();
    assert!(hydrated_tasks
        .iter()
        .any(|t| t["task_id"] == "worker_running_1" && t["status"] == "interrupted"));

    // Cyrillic FTS5 search survives close + reopen.
    let hits = reopened
        .search_messages_fts("ВЛАЖНОСТИ теплице", 10)
        .await
        .unwrap();
    assert!(!hits.is_empty());
    assert_eq!(hits[0].thread_id, thread_id);
}

#[tokio::test]
async fn test_acceptance_incremental_idle_consolidation_qdrant_watermark_and_backoff() {
    use axum::{
        extract::State as AxumState,
        http::StatusCode as AxumStatus,
        routing::{get, post, put},
        Json as AxumJson, Router as AxumRouter,
    };
    use engram_core::db::{ConversationDb, NewMessage, NewThread};
    use engram_core::memory_consolidator::{MemoryConsolidator, MAX_CONSOLIDATION_ATTEMPTS};
    use engram_core::qdrant_memory::QdrantMemoryStore;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Clone)]
    struct MockQdrantState {
        fail_writes: Arc<AtomicBool>,
        upserted_ids: Arc<Mutex<Vec<String>>>,
    }

    let qstate = MockQdrantState {
        fail_writes: Arc::new(AtomicBool::new(false)),
        upserted_ids: Arc::new(Mutex::new(Vec::new())),
    };

    let qrouter = AxumRouter::new()
        .route(
            "/collections/{name}",
            get(|AxumState(st): AxumState<MockQdrantState>| async move {
                if st.fail_writes.load(Ordering::SeqCst) {
                    (AxumStatus::SERVICE_UNAVAILABLE, AxumJson(json!({ "status": "error" })))
                } else {
                    (AxumStatus::OK, AxumJson(json!({ "result": { "status": "green" } })))
                }
            })
            .put(|| async { (AxumStatus::OK, AxumJson(json!({ "result": true }))) }),
        )
        .route(
            "/collections/{name}/points/scroll",
            post(|| async {
                (
                    AxumStatus::OK,
                    AxumJson(json!({ "result": { "points": [], "next_page_offset": null } })),
                )
            }),
        )
        .route(
            "/collections/{name}/points/query",
            post(|| async {
                (
                    AxumStatus::OK,
                    AxumJson(json!({ "result": { "points": [] } })),
                )
            }),
        )
        .route(
            "/collections/{name}/points",
            put(
                |AxumState(st): AxumState<MockQdrantState>, AxumJson(body): AxumJson<Value>| async move {
                    if st.fail_writes.load(Ordering::SeqCst) {
                        return (
                            AxumStatus::SERVICE_UNAVAILABLE,
                            AxumJson(json!({ "status": "unavailable" })),
                        );
                    }
                    if let Some(points) = body.get("points").and_then(|v| v.as_array()) {
                        let mut guard = st.upserted_ids.lock().await;
                        for pt in points {
                            if let Some(id) = pt.pointer("/payload/id").and_then(|v| v.as_str()) {
                                guard.push(id.to_string());
                            }
                        }
                    }
                    (AxumStatus::OK, AxumJson(json!({ "status": "ok" })))
                },
            ),
        )
        .with_state(qstate.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let qaddr = listener.local_addr().unwrap();
    let qhandle = tokio::spawn(async move {
        let _ = axum::serve(listener, qrouter).await;
    });

    let dir = TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
    let mem_cfg = MemoryConfig {
        obsidian_vault_path: dir.path().join("vault"),
        semantic_cache_file: dir.path().join("cache.json"),
        qdrant_url: format!("http://{qaddr}"),
        qdrant_collection: "engram_test".into(),
        qdrant_mock: false,
        ..MemoryConfig::default()
    };
    let store = QdrantMemoryStore::new(mem_cfg, None);
    store.initialize().await;

    let mock = InMemoryMockOpenCodeBackend::new(true);
    let opencode = OpenCodeClient::new(
        OpenCodeConfig::default(),
        None,
        Some(Arc::clone(&mock) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let consolidator =
        MemoryConsolidator::new(Arc::clone(&store), Arc::clone(&opencode), Arc::clone(&db), 8)
            .await;

    let thr = db.create_thread(NewThread::new(1_700_000_000_000)).await.unwrap();
    let mk = |id: &str, role: &str, content: &str, ts: i64| NewMessage {
        id: id.into(),
        thread_id: thr.id.clone(),
        turn_id: Some("turn-1".into()),
        role: role.into(),
        kind: Some("chat".into()),
        channel: Some("voice_local".into()),
        content: content.into(),
        reasoning_summary: None,
        choices_json: None,
        task_ref_json: None,
        interrupted: false,
        latency_json: None,
        created_at_ms: ts,
        consolidate_eligible: true,
    };

    // Idle Pass 1 (Qdrant healthy): commits watermark and writes stable episode_id.
    db.insert_message(mk("p1-u", "user", "Собираю домашний NAS на ZFS", 10_000), None)
        .await
        .unwrap();
    db.insert_message(
        mk("p1-a", "assistant", "Отличный выбор для надёжного хранения данных.", 10_500),
        None,
    )
    .await
    .unwrap();
    mock.set_next_reply(
        r#"{
            "skip": false,
            "episode": {"title": "Сборка домашнего NAS", "summary": "Владелец собирает домашний NAS на ZFS.", "importance": 0.8, "tags": ["nas"], "concepts": {"zfs": 0.95}},
            "topics": [{"id": "topic:homelab", "title": "Домашний сервер", "summary": "Инфраструктура дома", "importance": 0.88, "tags": ["сервер"], "concepts": {"сервер": 0.9}}],
            "facts": [],
            "edges": [{"source": "episode", "target": "topic:homelab", "weight": 0.9, "relation": "обсуждалась тема"}]
        }"#,
    )
    .await;
    let pass1 = consolidator.flush_idle().await.unwrap();
    let ep_id = pass1.episode_id.clone().expect("episode_id created");
    assert_eq!(
        db.count_pending_memory_messages(MAX_CONSOLIDATION_ATTEMPTS)
            .await
            .unwrap(),
        0
    );
    assert!(qstate.upserted_ids.lock().await.contains(&ep_id));

    // Idle Pass 2 (Qdrant unavailable -> 503): watermark MUST NOT advance, backoff armed.
    db.insert_message(
        mk("p2-u", "user", "Добавил два диска по 16 ТБ в зеркало", 20_000),
        None,
    )
    .await
    .unwrap();
    db.insert_message(
        mk("p2-a", "assistant", "Зеркало из двух дисков по 16 ТБ обеспечит отказоустойчивость.", 20_500),
        None,
    )
    .await
    .unwrap();
    let pass2_reply = r#"{
        "skip": false,
        "episode": {"title": "Сборка домашнего NAS", "summary": "Владелец собирает NAS на ZFS с зеркалом 2x16 ТБ.", "importance": 0.85, "tags": ["nas", "zfs"], "concepts": {"зеркало": 0.9}},
        "topics": [],
        "facts": [],
        "edges": []
    }"#;
    mock.set_next_reply(pass2_reply).await;
    qstate.fail_writes.store(true, Ordering::SeqCst);

    let failed = consolidator.flush_idle().await;
    assert!(failed.is_err(), "Qdrant 503 must fail consolidation before watermark commit");
    assert_eq!(
        db.count_pending_memory_messages(MAX_CONSOLIDATION_ATTEMPTS)
            .await
            .unwrap(),
        2,
        "messages must stay unconsolidated when Qdrant sync fails"
    );
    let pending_after_fail = db
        .fetch_unconsolidated_messages(&thr.id, MAX_CONSOLIDATION_ATTEMPTS, 10)
        .await
        .unwrap();
    assert_eq!(pending_after_fail.len(), 2);
    assert_eq!(pending_after_fail[0].consolidation_attempts, 1);
    assert!(pending_after_fail[0].consolidated_at_ms.is_none());
    assert!(consolidator.next_backoff_delay().await.is_some());

    // Immediate flush_idle respects per-thread backoff and does not invoke LLM again.
    let prompts_before_backoff = mock.recorded_prompts().await.len();
    let _ = consolidator.flush_idle().await.unwrap();
    assert_eq!(mock.recorded_prompts().await.len(), prompts_before_backoff);

    // Recovery: Qdrant comes back up; retry updates the SAME episode_id carrying rolling_summary and commits watermark.
    qstate.fail_writes.store(false, Ordering::SeqCst);
    mock.set_next_reply(pass2_reply).await;
    let recovered = consolidator.flush_now().await.unwrap();
    assert_eq!(recovered.episode_id.as_deref(), Some(ep_id.as_str()));
    assert_eq!(
        db.count_pending_memory_messages(MAX_CONSOLIDATION_ATTEMPTS)
            .await
            .unwrap(),
        0
    );
    let thr_after = db.get_thread(&thr.id).await.unwrap().unwrap();
    assert_eq!(
        thr_after.rolling_summary.as_deref(),
        Some("Владелец собирает NAS на ZFS с зеркалом 2x16 ТБ.")
    );
    // Retrying after Qdrant 503 must NOT append the same delta transcript twice into episode.body.
    let ep_node = store.get_node(&ep_id).await.expect("episode node exists");
    assert_eq!(
        ep_node
            .body
            .matches("Добавил два диска по 16 ТБ в зеркало")
            .count(),
        1,
        "episode.body must remain idempotent on retry after Qdrant 503: {}",
        ep_node.body
    );
    let prompts = mock.recorded_prompts().await;
    assert!(
        prompts
            .last()
            .unwrap()
            .text
            .contains("Владелец собирает домашний NAS на ZFS."),
        "second pass must carry rolling_summary from pass 1"
    );

    opencode.stop().await;
    qhandle.abort();
}

#[tokio::test]
async fn test_acceptance_idle_coordinator_soft_rotation_handoff_delete_and_non_dialogue_tts() {
    use engram_core::config::{DialogueRuntimeSettings, VoiceConfig, VoicePipelineMode};
    use engram_core::db::ConversationDb;
    use engram_core::dialogue::fsm::ResponseAudioTarget;
    use engram_core::dialogue::policy::DialogueMode;
    use engram_core::opencode::realtime_ws::RealtimeEvent;

    let dir = TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
    let store = StateStore::new(false);
    let backend = MockMemoryOpenCodeBackend::new(false);
    let oc_cfg = OpenCodeConfig {
        voice_thread_rotate_idle_sec: 1.0,
        voice_thread_rotate_soft_turns: 2,
        voice_thread_rotate_soft_tokens: 0,
        voice_thread_maintenance_idle_sec: 0.05,
        ..OpenCodeConfig::default()
    };
    let opencode = OpenCodeClient::new(
        oc_cfg,
        Some(store.clone()),
        Some(Arc::clone(&backend) as Arc<dyn OpenCodeBackend>),
    );
    opencode.start().await.unwrap();

    let fsm = DialogueFsm::new(
        DialogueConfig::default(),
        store.clone(),
        Arc::new(MockMlClient::from_voice_config(&VoiceConfig::default())),
        Arc::clone(&opencode),
        Arc::new(NoopStation),
        Arc::new(NoopPublisher),
        None,
        None,
        None,
        true,
    )
    .await;
    fsm.configure_db(Arc::clone(&db)).await;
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

    let initial_oc_sid = fsm.ensure_voice_thread().await.unwrap();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    fsm.attach_realtime_event_stream_for_test(ev_rx).await;
    ev_tx.send(RealtimeEvent::Connected).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Turn 1: OpenCode silent text turn.
    fsm.handle_text_message("Сколько планет в Солнечной системе?", false)
        .await
        .unwrap();
    backend.emit_event(
        "message.part.updated",
        json!({
            "type": "message.part.updated",
            "properties": {
                "sessionID": initial_oc_sid,
                "part": {
                    "id": "part-1",
                    "sessionID": initial_oc_sid,
                    "messageID": "turn-1",
                    "type": "text",
                    "text": "В Солнечной системе восемь планет."
                }
            }
        }),
    );
    backend.emit_event(
        "session.idle",
        json!({
            "type": "session.idle",
            "properties": { "sessionID": initial_oc_sid }
        }),
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Turn 2: pure Realtime turn -> reaches S_soft (2 turns).
    fsm.begin_realtime_turn_for_test(&[0u8; 640]).await;
    ev_tx
        .send(RealtimeEvent::UserTranscriptDone(
            "А какая из них самая большая?".to_string(),
        ))
        .unwrap();
    ev_tx
        .send(RealtimeEvent::AssistantTurnDone(
            "Самая большая планета — Юпитер.".to_string(),
        ))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    let before_tts = fsm.active_thread_row().await.expect("active thread");
    assert_eq!(before_tts.dialogue_turns, 2);
    let last_user_ts = before_tts
        .last_user_turn_at_ms
        .expect("last_user_turn_at_ms must be set");

    // Background one-shot TTS notification must NOT reset last_user_turn_at_ms.
    tokio::time::sleep(Duration::from_millis(30)).await;
    fsm.record_non_dialogue_message(
        "assistant",
        "system_notice",
        "notification",
        "Таймер завершён.",
        None,
    )
    .await;
    let _ = fsm
        .speak_one_shot_for_target("Таймер завершён.", false, ResponseAudioTarget::Station)
        .await;
    let after_tts = fsm.active_thread_row().await.unwrap();
    assert_eq!(after_tts.dialogue_turns, 2);
    assert_eq!(
        after_tts.last_user_turn_at_ms,
        Some(last_user_ts),
        "one-shot TTS notification must not reset last_user_turn_at_ms"
    );

    // Unified Idle coordinator must rotate automatically after T_rotate_idle (1s) + S_soft (2 turns).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let rotated_row = loop {
        if let Some(cur) = fsm.active_thread_row().await {
            if cur.id != before_tts.id {
                break cur;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for unified Idle coordinator soft rotation"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    let closed_old = db.get_thread(&before_tts.id).await.unwrap().unwrap();
    assert_eq!(closed_old.status, "closed");
    let handoff = rotated_row
        .handoff_json
        .as_deref()
        .expect("rotated thread must carry PreviousSessionHandoff");
    assert!(handoff.contains("Юпитер"));
    assert!(ev_tx.is_closed(), "soft rotation must tear down Realtime WS");

    // Async session/delete must be issued for the superseded OpenCode session (Bug T4).
    let del_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let deleted = backend
            .sent_requests
            .lock()
            .await
            .iter()
            .any(|(m, p)| m == "session/delete" && p["sessionID"] == initial_oc_sid);
        if deleted {
            break;
        }
        assert!(
            tokio::time::Instant::now() < del_deadline,
            "expected async session/delete for rotated OpenCode session"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    opencode.stop().await;
}

#[tokio::test]
async fn test_acceptance_http_threads_fts_special_chars_and_reset_validation() {
    use engram_core::db::{ConversationDb, NewMessage, NewThread};

    let dir = TempDir::new().unwrap();
    let db = Arc::new(ConversationDb::open(dir.path().join("engram.db")).unwrap());
    let thr = db
        .create_thread(NewThread::new(chrono::Utc::now().timestamp_millis()))
        .await
        .unwrap();
    db.insert_message(
        NewMessage {
            id: "http-fts-1".into(),
            thread_id: thr.id.clone(),
            turn_id: Some("t-1".into()),
            role: "user".into(),
            kind: Some("chat".into()),
            channel: Some("web_chat".into()),
            content: "Настрой маршрут foo:bar и проверь порт 8099".into(),
            reasoning_summary: None,
            choices_json: None,
            task_ref_json: None,
            interrupted: false,
            latency_json: None,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            consolidate_eligible: true,
        },
        None,
    )
    .await
    .unwrap();

    let mut cfg = AppConfig::default();
    cfg.server.host = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.admin_host = "127.0.0.1".into();
    cfg.server.admin_port = 0;
    cfg.server.admin_token = engram_core::config::SecretString::secret("acc-tok");
    cfg.opencode.mock_mode = true;

    let store = StateStore::new(false);
    let server = EngramHttpServer::new(cfg.clone(), store.clone());
    let opencode = OpenCodeClient::new(cfg.opencode.clone(), Some(store.clone()), None);
    opencode.start().await.unwrap();
    let fsm = DialogueFsm::new(
        cfg.dialogue.clone(),
        store.clone(),
        Arc::new(MockMlClient::from_voice_config(&cfg.voice)),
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

    // Unauthenticated reset rejected.
    let unauth = client
        .post(format!("{base}/api/dialogue/reset"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    // Invalid JSON rejected with 400.
    let bad_json = client
        .post(format!("{base}/api/dialogue/reset"))
        .bearer_auth("acc-tok")
        .body("{not-json")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_json.status(), 400);

    // Special FTS5 operators/punctuation never return 500.
    for tricky in [
        r#"--- ::: """ *** ()"#,
        r#"маршрут -порт: "NOT" OR (NEAR/3)*"#,
        r#"foo:bar"#,
    ] {
        let resp = client
            .get(format!("{base}/api/threads/search"))
            .bearer_auth("acc-tok")
            .query(&[("q", tricky)])
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            200,
            "FTS5 HTTP search must not error on {tricky:?}"
        );
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["ok"], true);
    }

    // Demo mode query rejects POST /api/dialogue/reset with 409 Conflict (demo_mode).
    let demo_blocked = client
        .post(format!("{base}/api/dialogue/reset?demo=degraded"))
        .bearer_auth("acc-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(demo_blocked.status(), 409);
    let demo_body: Value = demo_blocked.json().await.unwrap();
    assert_eq!(demo_body["error"], "demo_mode");

    // Empty body on POST /api/dialogue/reset defaults clear_handoff=true.
    let reset_ok = client
        .post(format!("{base}/api/dialogue/reset"))
        .bearer_auth("acc-tok")
        .send()
        .await
        .unwrap();
    assert_eq!(reset_ok.status(), 200);
    let reset_body: Value = reset_ok.json().await.unwrap();
    assert_eq!(reset_body["ok"], true);
    let new_tid = reset_body["thread_id"].as_str().unwrap();
    assert_ne!(new_tid, thr.id);
    let fresh = db.get_thread(new_tid).await.unwrap().unwrap();
    assert!(fresh.handoff_json.is_none());

    server.stop().await;
    opencode.stop().await;
}
