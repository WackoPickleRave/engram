use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use engram_core::config::{
    apply_agent_browser_child_env, load_dialogue_settings, load_media_playback_settings,
    load_opencode_settings, load_voice_settings, render_agent_browser_config,
    render_opencode_config_json, AppConfig, DialogueRuntimeSettings, MediaPlaybackSettings,
    OpenCodeRuntimeSettings, VoicePipelineMode, VoiceSettings,
};
use engram_core::db::ConversationDb;
use engram_core::dialogue::fsm::DialogueFsm;
use engram_core::dialogue::notifications::GentleNotificationQueue;
use engram_core::http_server::EngramHttpServer;
use engram_core::log_buffer::{LogBuffer, DEFAULT_LOG_BUFFER_CAPACITY};
use engram_core::media_client::MediaClient;
use engram_core::memory::{bootstrap_obsidian_vault, ensure_hf_cache_symlink, HistoryArchiver};
use engram_core::ml_client::{HttpMlClient, MlBackend, MockMlClient};
use engram_core::opencode::client::OpenCodeClient;
use engram_core::opencode::task_manager::BackgroundTaskManager;
use engram_core::t3_watch::T3WatchManager;
use engram_core::pulsar_bridge::{LedController, PulsarBridge};
use engram_core::skills::{
    ensure_skills_symlink, migrate_legacy_skills_dirs, seed_skills_dir, sync_to_opencode_home,
};
use engram_core::state::StateStore;
use tokio::sync::Notify;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

fn init_logging(level: &str, log_buffer: &LogBuffer) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(level.to_ascii_lowercase()));
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout())),
        )
        .with(log_buffer.layer())
        .init();
}

async fn poll_ml_worker_once(ml: &Arc<dyn MlBackend>, state_store: &StateStore) {
    match ml.readyz().await {
        Ok(rep) => {
            let vad_real = rep.vad.backend == "silero_onnx";
            let status = if rep.ready && vad_real && rep.stt.available && rep.tts.available {
                "ok"
            } else {
                "degraded"
            };
            let detail = format!(
                "VAD={}; STT={} ({}); TTS={} ({})",
                rep.vad.backend, rep.stt.engine, rep.stt.detail, rep.tts.engine, rep.tts.detail
            );
            state_store.update_voice(|v| {
                v.vad_backend = rep.vad.backend.clone();
                v.stt_engine = rep.stt.engine.clone();
                v.stt_available = rep.stt.available;
                v.stt_detail = rep.stt.detail.clone();
                v.tts_engine = rep.tts.engine.clone();
                v.tts_available = rep.tts.available;
                v.tts_detail = rep.tts.detail.clone();
            });
            state_store.set_service_health("voice-pipeline", status, detail);
        }
        Err(err) => {
            state_store.update_voice(|v| {
                v.stt_available = false;
                v.tts_available = false;
                v.stt_detail = format!("ML worker unreachable: {err}");
                v.tts_detail = format!("ML worker unreachable: {err}");
            });
            state_store.set_service_health(
                "voice-pipeline",
                "offline",
                format!("engram-ml-worker unreachable: {err}"),
            );
        }
    }
}

fn print_help() {
    println!(
        "engram-core {} — ENGRAM voice orchestrator, ESPHome Native API client, and OpenCode bridge\n\
         \n\
         USAGE:\n\
             engram-core [OPTIONS]\n\
         \n\
         OPTIONS:\n\
             -h, --help                         Print this help message and exit\n\
             -V, --version                      Print version information and exit\n\
             --check-config [PATH]              Validate engram.yaml schema and runtime settings\n\
         \n\
         CONFIGURATION:\n\
             Primary config: engram.yaml (set ENGRAM_CONFIG or mount at /etc/engram/engram.yaml).\n\
             Explicit environment variables override YAML values.",
        env!("CARGO_PKG_VERSION")
    );
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("engram-core {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let Some(pos) = args.iter().position(|a| a == "--check-config") {
        let explicit_path = args.get(pos + 1).filter(|a| !a.starts_with('-'));
        let mut os_env: HashMap<String, String> = std::env::vars().collect();
        if let Some(p) = explicit_path {
            if !Path::new(p).is_file() {
                anyhow::bail!("YAML config file not found: {p}");
            }
            os_env.insert("ENGRAM_CONFIG".to_string(), p.clone());
        }
        let (merged, loaded_path) =
            engram_core::yaml_config::build_merged_env_map(&os_env)?;
        let cfg = AppConfig::load_from_map(&merged);
        if let Err(err) = cfg.validate_runtime() {
            anyhow::bail!("Runtime config validation failed: {err}");
        }
        match loaded_path {
            Some(p) => println!("Config OK: {} (station_configured={}, web_port={}, bark_configured={})", p.display(), cfg.station.is_configured(), cfg.server.admin_public_port, cfg.bark.is_configured()),
            None => println!("Config OK (defaults/env, no engram.yaml found; web_port={})", cfg.server.admin_public_port),
        }
        return Ok(());
    }

    let (mut config, env_map, loaded_yaml_path) = AppConfig::load_with_env()?;
    let log_buffer = LogBuffer::new(DEFAULT_LOG_BUFFER_CAPACITY);
    init_logging(&config.server.log_level, &log_buffer);
    if let Some(ref p) = loaded_yaml_path {
        info!("Loaded structured YAML config from {}", p.display());
    }

    // Atomically render $OPENCODE_HOME/opencode.json (0600, no raw secrets on disk)
    let opencode_config_out = config.opencode.config_json_path();
    match render_opencode_config_json(&config.opencode, &opencode_config_out, &env_map) {
        Ok(true) => {
            info!(
                "Rendered OpenCode config to {}",
                opencode_config_out.display()
            );
        }
        Ok(false) => {}
        Err(err) => {
            warn!("Failed to render {}: {err}", opencode_config_out.display());
        }
    }

    let agent_browser_rendered = match render_agent_browser_config(
        &config.opencode.opencode_home,
        &config.opencode.workdir,
        &env_map,
    ) {
        Ok(true) => {
            info!(
                "Rendered agent-browser config at {}",
                config.opencode.agent_browser_config_path().display()
            );
            true
        }
        Ok(false) => false,
        Err(err) => {
            warn!("Failed to render agent-browser config: {err}");
            false
        }
    };

    let home_dir = env_map
        .get("HOME")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let seed_mode = env_map
        .get("ENGRAM_SKILLS_SEED_ON_STARTUP")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "auto".to_string());
    let seed_sources = [
        Path::new("core/skills"),
        Path::new("/usr/local/share/engram/skills"),
    ];
    let target_is_source = std::fs::canonicalize(&config.opencode.skills_dir)
        .ok()
        .is_some_and(|canon_dst| {
            seed_sources
                .iter()
                .filter_map(|src| std::fs::canonicalize(src).ok())
                .any(|canon_src| canon_src == canon_dst)
        });
    let should_seed = match seed_mode.as_str() {
        "always" | "1" | "true" => !target_is_source,
        "never" | "0" | "false" => false,
        _ => !target_is_source,
    };
    if should_seed {
        match seed_skills_dir(&seed_sources, &config.opencode.skills_dir) {
            Ok(report) => {
                info!(
                    "Seeded skills dir {} (seeded={}, upgraded={}, removed_legacy={}, skipped_existing={})",
                    config.opencode.skills_dir.display(),
                    report.seeded_files.len(),
                    report.upgraded_files.len(),
                    report.removed_legacy_files.len(),
                    report.skipped_existing
                );
            }
            Err(err) => {
                warn!(
                    "Failed to seed skills dir {}: {err}",
                    config.opencode.skills_dir.display()
                );
            }
        }
    } else {
        info!(
            "Using live mounted skills dir {} as source of truth (skipping startup re-seed)",
            config.opencode.skills_dir.display()
        );
    }
    if let Err(err) = ensure_skills_symlink(home_dir.as_deref(), &config.opencode.skills_dir) {
        warn!(
            "Failed to configure $HOME/.agents/skills symlink -> {}: {err}",
            config.opencode.skills_dir.display()
        );
    }
    if let Err(err) = sync_to_opencode_home(
        &config.opencode.opencode_home,
        &config.opencode.skills_dir,
    ) {
        warn!(
            "Failed to sync OpenCode home skills symlink -> {}: {err}",
            config.opencode.skills_dir.display()
        );
    }
    match migrate_legacy_skills_dirs(
        &config.opencode.opencode_home,
        home_dir.as_deref(),
        &config.opencode.skills_dir,
    ) {
        Ok(report) if !report.removed_entries.is_empty() || !report.migrated_files.is_empty() => {
            info!(
                "Migrated legacy skills into {} (migrated={}, skipped_existing={}, removed_legacy={})",
                config.opencode.skills_dir.display(),
                report.migrated_files.len(),
                report.skipped_existing,
                report.removed_entries.len()
            );
        }
        Ok(_) => {}
        Err(err) => {
            warn!("Failed to migrate legacy skills directories: {err}");
        }
    }

    ensure_hf_cache_symlink(home_dir.as_deref(), &config.memory.hf_home);
    if let Err(err) = bootstrap_obsidian_vault(
        &config.memory.obsidian_vault_path,
        Some(&config.opencode.workdir),
    ) {
        warn!(
            "Failed to bootstrap Obsidian vault at {}: {err}",
            config.memory.obsidian_vault_path.display()
        );
    } else {
        info!(
            "Obsidian vault ready at {}",
            config.memory.obsidian_vault_path.display()
        );
    }

    let conversation_db = Arc::new(
        ConversationDb::open_async(config.memory.db_path.clone()).await?,
    );
    match conversation_db
        .import_legacy_voice_thread_if_needed(&config.memory.voice_thread_file)
        .await
    {
        Ok(Some(imported)) => {
            info!(
                thread_id = %imported.id,
                opencode_session_id = ?imported.opencode_session_id,
                "Imported legacy voice_thread.json into engram.db"
            );
        }
        Ok(None) => {}
        Err(err) => {
            warn!("Failed to import legacy voice_thread.json into engram.db: {err}");
        }
    }
    match conversation_db.recover_inflight_on_startup().await {
        Ok(rep) => {
            if rep.tool_calls_interrupted > 0 || rep.background_tasks_interrupted > 0 {
                info!(
                    tool_calls_interrupted = rep.tool_calls_interrupted,
                    background_tasks_interrupted = rep.background_tasks_interrupted,
                    "Recovered interrupted in-flight work from engram.db on startup"
                );
            }
        }
        Err(err) => {
            warn!("Failed to recover in-flight SQLite records on startup: {err}");
        }
    }
    match conversation_db
        .prune_expired_threads(
            config.memory.history_retention_days,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
    {
        Ok(deleted) if deleted > 0 => {
            info!(
                deleted,
                retention_days = config.memory.history_retention_days,
                "Pruned expired closed dialogue threads on startup"
            );
        }
        Ok(_) => {}
        Err(err) => {
            warn!("Failed to prune expired SQLite dialogue threads on startup: {err}");
        }
    }

    let state_store = StateStore::new(config.server.demo_mode);
    state_store.set_opencode_metadata(
        &config.opencode.provider,
        &config.opencode.working_model,
        &config.voice.realtime_model,
        &config.opencode.interactive_effort,
        &config.opencode.tool_choice,
    );
    let initial_media_settings = load_media_playback_settings(
        &config.media.media_settings_file,
        MediaPlaybackSettings::from_media_config(&config.media),
    );
    config.media.duck_volume_level = initial_media_settings.duck_volume;
    config.media.radio_fixed_gain_db = initial_media_settings.radio_fixed_gain_db;
    let initial_opencode_settings = load_opencode_settings(
        &config.opencode.settings_file,
        OpenCodeRuntimeSettings::from_opencode_config(&config.opencode),
    );
    config.opencode.tool_progress_feedback_sec =
        initial_opencode_settings.tool_progress_feedback_sec;
    let yaml_pipeline_mode = config.voice.pipeline_mode;
    let initial_voice_settings = load_voice_settings(
        &config.voice.voice_settings_file,
        VoiceSettings {
            pipeline_mode: yaml_pipeline_mode,
        },
    );
    if yaml_pipeline_mode == VoicePipelineMode::Realtime
        && initial_voice_settings.pipeline_mode == VoicePipelineMode::Local
    {
        warn!(
            settings_file = %config.voice.voice_settings_file.display(),
            "engram.yaml configures voice.pipeline_mode=realtime, but persisted voice_settings.json overrides it to local; keeping local mode"
        );
    }
    config.voice.pipeline_mode = initial_voice_settings.pipeline_mode;
    if config.voice.pipeline_mode == VoicePipelineMode::Realtime
        && !config.voice.is_realtime_configured()
    {
        warn!("engram.yaml configures voice.pipeline_mode=realtime, but DashScope Realtime credentials (voice.realtime.api_key) are missing; overriding to local mode");
        config.voice.pipeline_mode = VoicePipelineMode::Local;
    }
    let initial_dialogue_settings = load_dialogue_settings(
        &config.dialogue.dialogue_settings_file,
        DialogueRuntimeSettings::from_dialogue_config(&config.dialogue),
    );
    config.dialogue.approval_timeout_sec = initial_dialogue_settings.approval_timeout_sec;
    config.dialogue.notify_idle_silence_sec = initial_dialogue_settings.notify_idle_silence_sec;
    config.dialogue.notify_coalesce_window_sec =
        initial_dialogue_settings.notify_coalesce_window_sec;
    state_store.set_media_playback_settings(initial_media_settings);
    if let Err(msg) = config.validate_runtime() {
        error!("Configuration validation failed: {msg}");
        state_store.set_service_health("engram-core", "degraded", msg);
    }

    let http_server = Arc::new(EngramHttpServer::with_log_buffer(
        config.clone(),
        state_store.clone(),
        log_buffer,
    ));
    http_server.set_conversation_db(Arc::clone(&conversation_db)).await;
    let active_yaml_path = loaded_yaml_path
        .or_else(|| {
            env_map
                .get("ENGRAM_CONFIG")
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("engram.yaml"));
    http_server.set_yaml_config_path(Some(active_yaml_path)).await;
    http_server.set_render_env_map(env_map.clone()).await;
    let media_client = Arc::new(MediaClient::new(&config.media)?);

    let ml: Arc<dyn MlBackend> = if config.ml_worker.mock_mode {
        info!("Using MockMlClient (ENGRAM_ML_MOCK=1)");
        Arc::new(MockMlClient::from_voice_config(&config.voice))
    } else {
        Arc::new(HttpMlClient::new(&config.ml_worker, &config.voice)?)
    };

    let opencode = OpenCodeClient::new(config.opencode.clone(), Some(state_store.clone()), None);
    let mut opencode_child_env = engram_core::yaml_config::collect_opencode_child_env(&env_map);
    apply_agent_browser_child_env(
        &mut opencode_child_env,
        &config.opencode,
        &env_map,
        agent_browser_rendered,
    );
    opencode.set_extra_env(opencode_child_env);
    let pulsar = PulsarBridge::new(
        config.station.clone(),
        state_store.clone(),
        Arc::clone(&media_client),
    );

    let mc_for_cmd = Arc::clone(&media_client);
    let mc_for_duck = Arc::clone(&media_client);
    let fsm = DialogueFsm::new(
        config.dialogue.clone(),
        state_store.clone(),
        Arc::clone(&ml),
        Arc::clone(&opencode),
        pulsar.clone(),
        http_server.clips(),
        Some(Arc::new(move |cmd| {
            let mc = Arc::clone(&mc_for_cmd);
            Box::pin(async move { mc.control(&cmd.action, cmd.value.as_deref()).await })
        })),
        Some(Arc::new(move |active| {
            let mc = Arc::clone(&mc_for_duck);
            Box::pin(async move {
                mc.set_ducking(active).await;
            })
        })),
        None,
        config.voice.tts_streaming_single_http,
    )
    .await;
    fsm.configure_voice(config.voice.clone()).await;
    fsm.set_dialogue_settings(initial_dialogue_settings).await;
    let memory_store = http_server.memory_store();
    memory_store.initialize().await;
    let memory_consolidator = engram_core::memory_consolidator::MemoryConsolidator::new(
        Arc::clone(&memory_store),
        Arc::clone(&opencode),
        Arc::clone(&conversation_db),
        config.memory.consolidate_max_turns,
    )
    .await;
    http_server
        .set_memory_consolidator(Arc::clone(&memory_consolidator))
        .await;
    let history_archiver = HistoryArchiver::for_config(&config.memory);
    fsm.configure_db(Arc::clone(&conversation_db)).await;
    fsm.configure_memory_consolidator(Arc::clone(&memory_consolidator));
    fsm.configure_memory(config.memory.clone(), history_archiver)
        .await;

    pulsar.attach_fsm(Arc::clone(&fsm)).await;
    pulsar
        .ensure_follow_up_duration(initial_dialogue_settings.follow_up_max_sec.ceil())
        .await;
    http_server.set_dialogue_fsm(Arc::clone(&fsm)).await;
    http_server.set_pulsar_bridge(Arc::clone(&pulsar)).await;
    http_server
        .set_led_controller(Arc::clone(&pulsar) as Arc<dyn LedController>)
        .await;

    let bark_settings_file = config
        .voice
        .voice_settings_file
        .parent()
        .map(|p| p.join("bark_settings.json"));
    let phone_notifier: Arc<dyn engram_core::notify::PhoneNotifier> = Arc::new(
        engram_core::notify::BarkNotifier::new_with_settings_file(
            config.bark.clone(),
            bark_settings_file,
        )?,
    );
    if phone_notifier.is_configured() {
        info!(
            "Phone notifications enabled: provider={}, server={}, background_tasks={}",
            phone_notifier.provider_name(),
            phone_notifier.server_url(),
            phone_notifier.notify_background_tasks(),
        );
    } else {
        info!("Phone notifications not configured (set BARK_DEVICE_KEY to enable Bark push).");
    }
    http_server
        .set_phone_notifier(Arc::clone(&phone_notifier))
        .await;
    let admin_ui_url = config.server.admin_ui_public_url();
    fsm.configure_phone_notifier(Arc::clone(&phone_notifier), admin_ui_url);

    let task_manager = BackgroundTaskManager::new(
        Arc::clone(&opencode),
        state_store.clone(),
        None,
    )
    .await;
    task_manager.set_db(Arc::clone(&conversation_db));

    let fsm_for_state = Arc::clone(&fsm);
    let fsm_for_idle = Arc::clone(&fsm);
    let fsm_for_ready = Arc::clone(&fsm);
    let fsm_for_speak = Arc::clone(&fsm);
    let fsm_for_batch = Arc::clone(&fsm);
    let store_for_speak = state_store.clone();
    let tm_for_siblings = Arc::clone(&task_manager);
    let notifications = Arc::new(
        GentleNotificationQueue::new_with_target(
            Arc::new(move || fsm_for_state.state()),
            Arc::new(move || fsm_for_idle.idle_since()),
            Arc::new(move |phrase, target| {
                let f = Arc::clone(&fsm_for_speak);
                let st = store_for_speak.clone();
                Box::pin(async move {
                    let msg_id = engram_core::state::new_message_id();
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    st.add_transcript_with_meta(
                        Some(msg_id.clone()),
                        Some(now_ms),
                        "assistant",
                        &phrase,
                        None,
                    );
                    f.record_non_dialogue_message_with_meta(
                        Some(msg_id),
                        Some(now_ms),
                        "assistant",
                        "system_notice",
                        "notification",
                        &phrase,
                        None,
                    )
                    .await;
                    f.speak_one_shot_for_target(&phrase, false, target).await
                })
            }),
            initial_dialogue_settings.notify_idle_silence_sec,
            initial_dialogue_settings.notify_coalesce_window_sec,
            config.dialogue.notify_max_queue_size,
        )
        .with_delivery_ready(Arc::new(move || {
            fsm_for_ready.can_deliver_background_notification()
        }))
        .with_active_siblings(Arc::new(move || tm_for_siblings.has_active_tasks()))
        .with_batch_deliver(Arc::new(move |items, target| {
            let f = Arc::clone(&fsm_for_batch);
            Box::pin(async move { f.deliver_background_notification_batch(items, target).await })
        })),
    );
    http_server
        .set_notification_queue(Arc::clone(&notifications))
        .await;

    let notif_for_tasks = Arc::clone(&notifications);
    let phone_for_tasks = Arc::clone(&phone_notifier);
    task_manager
        .set_completion_notify(Arc::new(move |payload| {
            let phone_title = payload.title.clone();
            let phone_status = payload.status.clone();
            let phone_summary = payload.summary.clone();
            notif_for_tasks.enqueue_completion(payload);
            if phone_for_tasks.is_configured() && phone_for_tasks.notify_background_tasks() {
                let notifier = Arc::clone(&phone_for_tasks);
                let msg = engram_core::notify::format_task_phone_notification(
                    &phone_title,
                    &phone_status,
                    &phone_summary,
                );
                tokio::spawn(async move {
                    if let Err(err) = notifier.send(&msg).await {
                        warn!("Failed to mirror task notification to phone: {err}");
                    }
                });
            }
        }))
        .await;

    let fsm_for_silent = Arc::clone(&fsm);
    task_manager
        .set_silent_completion(Arc::new(move |payload| {
            let f = Arc::clone(&fsm_for_silent);
            tokio::spawn(async move {
                f.record_silent_worker_completion(payload).await;
            });
        }))
        .await;

    let tm_req = Arc::clone(&task_manager);
    let tm_res = Arc::clone(&task_manager);
    fsm.set_background_approval_hooks(
        Some(Arc::new(move |tid, action, aid| {
            let tm = Arc::clone(&tm_req);
            Box::pin(async move { tm.mark_waiting_approval(&tid, &action, Some(&aid)).await })
        })),
        Some(Arc::new(move |tid, approved| {
            let tm = Arc::clone(&tm_res);
            Box::pin(async move {
                tm.mark_approval_resolved(&tid, approved).await;
            })
        })),
    )
    .await;

    http_server
        .set_task_manager(Arc::clone(&task_manager))
        .await;
    fsm.set_task_manager(Arc::clone(&task_manager));
    if !config.opencode.mock_mode {
        let voice_front = engram_core::opencode::voice_front::VoiceFrontClient::http_for_opencode(
            Arc::clone(&opencode),
            Some(Arc::clone(&task_manager)),
            Some(Arc::clone(&media_client)),
            Some(Arc::clone(&memory_store)),
        );
        fsm.set_voice_front(voice_front);
    }
    http_server.set_opencode_client(Arc::clone(&opencode)).await;
    fsm.configure_skills_dir(config.opencode.skills_dir.clone());

    let notif_for_t3 = Arc::clone(&notifications);
    let phone_for_t3 = Arc::clone(&phone_notifier);
    let t3_watch = Arc::new(
        T3WatchManager::new(
            config.t3.bridge_url.clone(),
            config.t3.bridge_token.expose().to_string(),
            config.t3.watch_poll_interval_sec,
            Arc::new(|_, _, _, _| {}),
        )
        .with_targeted_notify(Arc::new(move |wid, title, status, summary, target| {
            notif_for_t3.enqueue_with_target(wid, title, status, summary, target);
            if phone_for_t3.is_configured() && phone_for_t3.notify_background_tasks() {
                let notifier = Arc::clone(&phone_for_t3);
                let msg = engram_core::notify::format_task_phone_notification(
                    title, status, summary,
                );
                tokio::spawn(async move {
                    if let Err(err) = notifier.send(&msg).await {
                        warn!("Failed to mirror T3 watch notification to phone: {err}");
                    }
                });
            }
        }))
        .with_state_store(state_store.clone()),
    );
    t3_watch.start().await;
    http_server.set_t3_watch(Arc::clone(&t3_watch)).await;

    http_server
        .set_media_client(Arc::clone(&media_client))
        .await;

    // Hydrate StateStore recent cross-thread transcript window + background tasks from engram.db before serving UI/SSE.
    let active_thread = match conversation_db.get_active_thread().await {
        Ok(thr) => thr,
        Err(err) => {
            warn!("Failed to read active thread from engram.db for hydration: {err}");
            None
        }
    };
    match conversation_db.get_recent_messages(120).await {
        Ok(rows) if !rows.is_empty() => {
            let count = rows.len();
            state_store.hydrate_transcript_from_db(
                rows,
                active_thread
                    .as_ref()
                    .map(|t| (t.id.as_str(), t.created_at_ms)),
            );
            info!(
                active_thread_id = active_thread
                    .as_ref()
                    .map(|t| t.id.as_str())
                    .unwrap_or("none"),
                messages = count,
                "Hydrated StateStore cross-thread transcript window from engram.db"
            );
        }
        Ok(_) => {}
        Err(err) => {
            warn!("Failed to hydrate transcript from engram.db: {err}");
        }
    }
    match conversation_db.list_background_tasks(50).await {
        Ok(rows) if !rows.is_empty() => {
            let count = rows.len();
            state_store.hydrate_tasks_from_db(rows);
            info!(
                tasks = count,
                "Hydrated StateStore background tasks from engram.db"
            );
        }
        Ok(_) => {}
        Err(err) => {
            warn!("Failed to hydrate background tasks from engram.db: {err}");
        }
    }

    // Initial voice health probe + best-effort non-blocking hold-cue PCM pre-cache
    poll_ml_worker_once(&ml, &state_store).await;
    {
        let fsm_prewarm = Arc::clone(&fsm);
        tokio::spawn(async move {
            let _ = fsm_prewarm.prewarm_hold_cue().await;
        });
    }

    http_server.start().await?;
    pulsar.start().await;
    if let Err(err) = opencode.start().await {
        warn!("OpenCode Server failed to start (running degraded): {err}");
        state_store.set_service_health(
            "opencode-server",
            "offline",
            format!("Startup error: {err}"),
        );
    } else {
        fsm.spawn_warmup_voice_thread();
        fsm.schedule_idle_coordinator().await;
    }
    notifications.start().await;

    let station_ip_for_ma = if !config.station.mock_mode {
        config.station.ip.expose().trim().to_string()
    } else {
        String::new()
    };

    // Immediate initial Music Assistant probe so auto-bootstrap happens right away at startup.
    poll_music_assistant_once(&media_client, &state_store, &station_ip_for_ma).await;

    let stop_notify = Arc::new(Notify::new());

    let calendar_scheduler_task = engram_core::calendar_scheduler::spawn_calendar_scheduler(
        Arc::clone(&conversation_db),
        Arc::clone(&task_manager),
        Arc::clone(&stop_notify),
    );

    // Background probe loop for ML worker, Music Assistant, and Browser Audio Bridge
    let probe_stop = Arc::clone(&stop_notify);
    let probe_ml = Arc::clone(&ml);
    let probe_mc = Arc::clone(&media_client);
    let probe_store = state_store.clone();
    let probe_task = tokio::spawn(async move {
        loop {
            poll_ml_worker_once(&probe_ml, &probe_store).await;
            poll_music_assistant_once(&probe_mc, &probe_store, &station_ip_for_ma).await;

            let (br_ok, br_data) = probe_mc.probe_browser_bridge().await;
            let idle_action = probe_mc.evaluate_browser_idle_stop(br_ok, &br_data).await;
            let br_status_str = if br_ok {
                "connected".to_string()
            } else {
                br_data
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("offline")
                    .to_string()
            };
            let br_url = br_data
                .get("active_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let br_streaming = match idle_action {
                engram_core::media_client::BrowserIdleAction::StoppedIdleStream => false,
                engram_core::media_client::BrowserIdleAction::ReconnectedOnActivity => true,
                engram_core::media_client::BrowserIdleAction::None => br_data
                    .get("streaming")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            };
            let br_title = br_data
                .get("media_title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let br_artist = br_data
                .get("media_artist")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let br_paused = br_data.get("media_paused").and_then(|v| v.as_bool());
            let br_audio_active = br_data.get("audio_active").and_then(|v| v.as_bool());
            probe_store.update_media(|m| {
                m.browser_bridge_connected = br_ok;
                m.browser_bridge_status = br_status_str.clone();
                m.browser_active_url = br_url;
                m.browser_streaming = br_streaming;
                m.browser_audio_active = if br_ok { br_audio_active } else { None };
                if br_ok && br_streaming {
                    if !br_title.is_empty() {
                        m.track_title = br_title;
                    }
                    if !br_artist.is_empty() {
                        m.artist = br_artist;
                    }
                    if let Some(paused) = br_paused {
                        m.playback_state = if paused { "paused" } else { "playing" }.to_string();
                    }
                }
            });
            probe_store.set_service_health(
                "browser-audio-bridge",
                if br_ok { "ok" } else { "offline" },
                if br_ok { "Ready".to_string() } else { br_status_str },
            );

            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                _ = probe_stop.notified() => break,
            }
        }
    });

    info!("ENGRAM Core started successfully.");
    wait_for_shutdown_signal().await;
    info!("Shutting down ENGRAM Core...");

    stop_notify.notify_waiters();
    calendar_scheduler_task.abort();
    let _ = calendar_scheduler_task.await;
    probe_task.abort();
    let _ = probe_task.await;
    notifications.stop().await;
    task_manager.stop_all().await;
    pulsar.stop().await;
    opencode.stop().await;
    http_server.stop().await;
    if let Err(err) = conversation_db.checkpoint_and_optimize().await {
        warn!("Failed to checkpoint and optimize engram.db on shutdown: {err}");
    }
    info!("ENGRAM Core shutdown complete.");
    Ok(())
}

async fn poll_music_assistant_once(mc: &MediaClient, store: &StateStore, station_ip: &str) {
    let (ma_ok, ma_detail) = mc.probe_music_assistant().await;
    let ma_health_status = if ma_ok {
        "ok"
    } else if ma_detail.contains("login required")
        || ma_detail.contains("setup")
        || ma_detail.contains("auth")
    {
        "degraded"
    } else {
        "offline"
    };
    store.update_media(|m| {
        m.music_assistant_connected = ma_ok;
        m.music_assistant_status = ma_detail.clone();
    });
    store.set_service_health("music-assistant", ma_health_status, ma_detail);
    if ma_ok {
        mc.ensure_station_and_default_providers(station_ip).await;
        let now = mc.now_playing().await;
        if now.connected {
            store.update_media(|m| {
                m.source = now.source;
                m.playback_state = now.state;
                m.track_title = now.title;
                m.artist = now.artist;
                m.volume = now.volume;
            });
        }
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut sigint = signal(SignalKind::interrupt()).expect("SIGINT handler");
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
