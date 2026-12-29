use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, Result};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use tracing::{debug, warn};
use url::Url;
use uuid::Uuid;

const DIRECT_AUDIO_EXTS: &[&str] = &[
    ".mp3", ".ogg", ".opus", ".flac", ".wav", ".m4a", ".aac", ".m3u8", ".pls",
];

const CACHE_AUDIO_EXTS: &[&str] = &["m4a", "mp3", "opus", "ogg", "webm", "wav"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackSettings {
    pub mode: String,
    pub browser_music_service: String,
    pub service_url: Option<String>,
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            mode: "link".to_string(),
            browser_music_service: "youtube_music".to_string(),
            service_url: Some("https://music.youtube.com".to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NowPlayingInfo {
    pub connected: bool,
    pub state: String,
    pub source: String,
    pub title: String,
    pub artist: String,
    pub position_sec: Option<f64>,
    pub duration_sec: Option<f64>,
    pub volume: Option<i32>,
    pub queue_preview: Vec<String>,
    pub player_id: Option<String>,
}

impl Default for NowPlayingInfo {
    fn default() -> Self {
        Self {
            connected: false,
            state: "idle".to_string(),
            source: "none".to_string(),
            title: String::new(),
            artist: String::new(),
            position_sec: None,
            duration_sec: None,
            volume: None,
            queue_preview: Vec::new(),
            player_id: None,
        }
    }
}

pub struct MediaServiceClient {
    ma_url: String,
    ma_token: RwLock<String>,
    core_internal_url: String,
    admin_token: String,
    refresh_mutex: AsyncMutex<()>,
    player_name: String,
    bridge_url: String,
    bridge_stream_url: String,
    media_cache_dir: PathBuf,
    media_cache_max_bytes: u64,
    media_cache_base_url: String,
    client: Client,
    cached_player_id: Mutex<Option<String>>,
}

impl MediaServiceClient {
    pub fn new(
        music_assistant_url: String,
        music_assistant_token: String,
        player_name: String,
        browser_bridge_url: String,
        browser_bridge_stream_url: String,
    ) -> Result<Self> {
        let ma_url = music_assistant_url.trim_end_matches('/').to_string();
        let bridge_url = browser_bridge_url.trim_end_matches('/').to_string();
        let stream_url = if browser_bridge_stream_url.trim().is_empty() {
            format!("{bridge_url}/stream.flac")
        } else {
            browser_bridge_stream_url.trim().to_string()
        };
        let client = Client::builder().timeout(Duration::from_secs(10)).build()?;
        Ok(Self {
            ma_url,
            ma_token: RwLock::new(music_assistant_token.trim().to_string()),
            core_internal_url: "http://127.0.0.1:8099".to_string(),
            admin_token: String::new(),
            refresh_mutex: AsyncMutex::new(()),
            player_name,
            bridge_url,
            bridge_stream_url: stream_url,
            media_cache_dir: PathBuf::from("/var/lib/engram/data/media_cache"),
            media_cache_max_bytes: 1_073_741_824,
            media_cache_base_url: "http://engram-core:8095".to_string(),
            client,
            cached_player_id: Mutex::new(None),
        })
    }

    pub fn with_core_auth(mut self, core_internal_url: String, admin_token: String) -> Self {
        let trimmed = core_internal_url.trim().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            self.core_internal_url = trimmed;
        }
        self.admin_token = admin_token.trim().to_string();
        self
    }

    pub fn with_media_cache(
        mut self,
        cache_dir: PathBuf,
        max_bytes: u64,
        base_url: String,
    ) -> Self {
        self.media_cache_dir = cache_dir;
        self.media_cache_max_bytes = max_bytes;
        let trimmed = base_url.trim().trim_end_matches('/').to_string();
        if !trimmed.is_empty() {
            self.media_cache_base_url = trimmed;
        }
        self
    }

    pub fn from_env() -> Result<Self> {
        let ma_url = std::env::var("MUSIC_ASSISTANT_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://music-assistant:8095".to_string());
        let ma_token = std::env::var("MUSIC_ASSISTANT_TOKEN").unwrap_or_default();
        let player_name = std::env::var("MUSIC_ASSISTANT_PLAYER_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Яндекс Станция 2".to_string());
        let bridge_url = std::env::var("BROWSER_AUDIO_BRIDGE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://browser-audio-bridge:8098".to_string());
        let stream_url = std::env::var("BROWSER_AUDIO_STREAM_URL").unwrap_or_default();
        let core_internal_url = std::env::var("ENGRAM_CORE_INTERNAL_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:8099".to_string());
        let admin_token = std::env::var("ENGRAM_ADMIN_TOKEN").unwrap_or_default();
        let cache_dir = std::env::var("MEDIA_CACHE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/lib/engram/data/media_cache"));
        let cache_max_bytes = std::env::var("MEDIA_CACHE_MAX_BYTES")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(1_073_741_824);
        let cache_base_url = std::env::var("MEDIA_CACHE_BASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://engram-core:8095".to_string());
        Ok(Self::new(ma_url, ma_token, player_name, bridge_url, stream_url)?
            .with_core_auth(core_internal_url, admin_token)
            .with_media_cache(cache_dir, cache_max_bytes, cache_base_url))
    }

    async fn refresh_ma_token_from_core(&self, force: bool) -> Result<String> {
        let _guard = self.refresh_mutex.lock().await;
        if !force {
            let current = self.ma_token.read().await.clone();
            if !current.is_empty() {
                return Ok(current);
            }
        }

        let url = format!(
            "{}/api/media/music-assistant/refresh",
            self.core_internal_url
        );
        let mut req = self.client.post(&url).json(&json!({ "force": force }));
        if !self.admin_token.is_empty() {
            req = req.bearer_auth(&self.admin_token);
        }
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(anyhow!(
                "Failed to refresh Music Assistant token from engram-core (HTTP {})",
                status.as_u16()
            ));
        }
        let data: Value = resp.json().await?;
        let token = data
            .get("token")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("engram-core refresh response missing token"))?;
        *self.ma_token.write().await = token.clone();
        Ok(token)
    }

    async fn send_ma_api(
        &self,
        command: &str,
        args: &Value,
        token: &str,
        timeout: Option<Duration>,
    ) -> Result<reqwest::Response> {
        let mut req = self
            .client
            .post(format!("{}/api", self.ma_url))
            .json(&json!({
                "message_id": &Uuid::new_v4().simple().to_string()[..10],
                "command": command,
                "args": args,
            }));
        if let Some(dur) = timeout {
            req = req.timeout(dur);
        }
        if !token.is_empty() {
            req = req.bearer_auth(token);
        }
        Ok(req.send().await?)
    }

    async fn ma_command(&self, command: &str, args: Value) -> Result<Value> {
        self.ma_command_with_timeout(command, args, None).await
    }

    async fn ma_command_with_timeout(
        &self,
        command: &str,
        args: Value,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let mut token = self.ma_token.read().await.clone();
        if token.is_empty() {
            token = self.refresh_ma_token_from_core(false).await?;
        }

        let mut resp = self.send_ma_api(command, &args, &token, timeout).await?;
        let mut status = resp.status();

        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            let refreshed = self.refresh_ma_token_from_core(true).await?;
            resp = self.send_ma_api(command, &args, &refreshed, timeout).await?;
            status = resp.status();
        }

        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "Music Assistant API HTTP {status}: {}",
                &body[..body.len().min(200)]
            ));
        }
        let data: Value = resp.json().await?;
        if let Some(code) = data.get("error_code") {
            let details = data.get("details").and_then(|v| v.as_str()).unwrap_or("");
            return Err(anyhow!("Music Assistant error {code}: {details}"));
        }
        Ok(data.get("result").cloned().unwrap_or(data))
    }

    pub async fn resolve_player_id(&self) -> Option<String> {
        if let Some(id) = self.cached_player_id.lock().unwrap().clone() {
            return Some(id);
        }
        let players = match self.ma_command("players/all", json!({})).await {
            Ok(Value::Array(arr)) => arr,
            Ok(_) => return None,
            Err(err) => {
                debug!("Unable to fetch Music Assistant players: {err}");
                return None;
            }
        };
        let target = self.player_name.to_lowercase();
        for p in &players {
            let name = p
                .get("display_name")
                .or_else(|| p.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_lowercase();
            let pid = p.get("player_id").and_then(|v| v.as_str()).unwrap_or("");
            if !pid.is_empty()
                && (name.contains(&target) || name.contains("sendspin") || name.contains("station"))
            {
                *self.cached_player_id.lock().unwrap() = Some(pid.to_string());
                return Some(pid.to_string());
            }
        }
        for p in &players {
            if p.get("available").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let Some(pid) = p.get("player_id").and_then(|v| v.as_str()) {
                    *self.cached_player_id.lock().unwrap() = Some(pid.to_string());
                    return Some(pid.to_string());
                }
            }
        }
        None
    }

    pub async fn fetch_playback_settings(&self) -> PlaybackSettings {
        let url = format!("{}/internal/media/playback-mode", self.core_internal_url);
        let mut req = self.client.get(&url).timeout(Duration::from_secs(2));
        if !self.admin_token.is_empty() {
            req = req.bearer_auth(&self.admin_token);
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) => {
                debug!("Failed to fetch playback settings from {url}: {err}; using default");
                return PlaybackSettings::default();
            }
        };
        if !resp.status().is_success() {
            debug!(
                "Playback settings endpoint {url} returned {}; using default",
                resp.status()
            );
            return PlaybackSettings::default();
        }
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(err) => {
                warn!("Invalid playback settings JSON from {url}: {err}; using default");
                return PlaybackSettings::default();
            }
        };
        let mode = match body.get("mode").and_then(|v| v.as_str()) {
            Some("browser") => "browser".to_string(),
            _ => "link".to_string(),
        };
        let browser_music_service = body
            .get("browser_music_service")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("youtube_music")
            .to_string();
        let service_url = match body.get("service_url") {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            Some(Value::Null) => None,
            _ => match browser_music_service.as_str() {
                "youtube_music" => Some("https://music.youtube.com".to_string()),
                "yandex_music" => Some("https://music.yandex.ru".to_string()),
                "vk_music" => Some("https://vk.com/audio".to_string()),
                "youtube" => Some("https://www.youtube.com".to_string()),
                "auto" => None,
                _ => Some("https://music.youtube.com".to_string()),
            },
        };
        PlaybackSettings {
            mode,
            browser_music_service,
            service_url,
        }
    }

    pub async fn search_and_play(&self, query: &str, media_type: &str, source: &str) -> Result<Value> {
        self.search_and_play_with_queue_mode(query, media_type, source, "play")
            .await
    }

    pub async fn search_and_play_with_queue_mode(
        &self,
        query: &str,
        media_type: &str,
        source: &str,
        queue_mode: &str,
    ) -> Result<Value> {
        let ma_option = match queue_mode.trim().to_ascii_lowercase().as_str() {
            "add" | "enqueue" => "add",
            "next" | "play_next" => "next",
            _ => "play",
        };
        let settings = self.fetch_playback_settings().await;
        if settings.mode == "browser" {
            return Ok(json!({
                "ok": false,
                "mode": "browser",
                "action_required": "use_agent_browser",
                "preferred_service": settings.browser_music_service,
                "preferred_service_url": settings.service_url,
                "error": "Media playback mode is set to 'browser'. Open the preferred music service in the shared browser via agent-browser and call media_play_browser_audio(action='start').",
            }));
        }

        let Some(player_id) = self.resolve_player_id().await else {
            return Ok(json!({ "ok": false, "error": "No available Music Assistant player found" }));
        };
        let search_res = self
            .ma_command(
                "music/search",
                json!({
                    "search_query": query,
                    "media_types": [media_type],
                    "limit": 5,
                }),
            )
            .await?;

        let bucket_key = format!("{media_type}s");
        let bucket = search_res
            .get(&bucket_key)
            .or_else(|| search_res.get("tracks"))
            .and_then(|v| v.as_array());

        let mut item_uri = String::new();
        let mut title = query.to_string();
        if let Some(first) = bucket.and_then(|arr| arr.first()) {
            item_uri = first
                .get("uri")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(name) = first.get("name").and_then(|v| v.as_str()) {
                if !name.is_empty() {
                    title = name.to_string();
                }
            }
        }
        if item_uri.is_empty() {
            return Ok(json!({
                "ok": false,
                "error": format!("No {media_type} matches found for '{query}'"),
            }));
        }

        self.ma_command(
            "player_queues/play_media",
            json!({
                "queue_id": player_id,
                "media": item_uri,
                "option": ma_option,
            }),
        )
        .await?;

        Ok(json!({
            "ok": true,
            "player_id": player_id,
            "media_type": media_type,
            "source": source,
            "queue_mode": ma_option,
            "title": title,
            "uri": item_uri,
        }))
    }

    async fn probe_yt_dlp_metadata(&self, yt_dlp: &Path, safe_url: &str) -> Option<Value> {
        let child = Command::new(yt_dlp)
            .args([
                "--no-playlist",
                "--dump-single-json",
                "--no-download",
                "--",
                safe_url,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .ok()?
            .ok()?;
        if !output.status.success() || output.stdout.is_empty() {
            return None;
        }
        serde_json::from_slice::<Value>(&output.stdout).ok()
    }

    async fn resolve_progressive_fallback(&self, yt_dlp: &Path, safe_url: &str) -> Option<String> {
        let child = Command::new(yt_dlp)
            .args([
                "--no-playlist",
                "-f",
                "bestaudio[protocol^=http][ext!=m3u8]/bestaudio/best",
                "--dump-single-json",
                "--no-download",
                "--",
                safe_url,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
            .await
            .ok()?
            .ok()?;
        if !output.status.success() || output.stdout.is_empty() {
            return None;
        }
        let info = serde_json::from_slice::<Value>(&output.stdout).ok()?;
        info.get("url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    }

    async fn download_to_cache(&self, yt_dlp: &Path, safe_url: &str, key: &str) -> Option<String> {
        if let Err(err) = tokio::fs::create_dir_all(&self.media_cache_dir).await {
            warn!("Failed to create MEDIA_CACHE_DIR {:?}: {err}", self.media_cache_dir);
            return None;
        }
        let tmp_prefix = format!("tmp_{key}_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let tmp_template = self
            .media_cache_dir
            .join(format!("{tmp_prefix}.%(ext)s"));
        let tmp_m4a = self.media_cache_dir.join(format!("{tmp_prefix}.m4a"));
        let final_name = format!("{key}.m4a");
        let final_path = self.media_cache_dir.join(&final_name);

        let spawn_res = Command::new(yt_dlp)
            .args([
                "--no-playlist",
                "--no-part",
                "-f",
                "bestaudio[ext=m4a]/bestaudio[ext=mp3]/bestaudio/best",
                "-x",
                "--audio-format",
                "m4a",
                "--audio-quality",
                "0",
                "--max-filesize",
                "200M",
                "-o",
                &tmp_template.to_string_lossy(),
                "--",
                safe_url,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn();

        let Ok(child) = spawn_res else {
            cleanup_tmp_files(&self.media_cache_dir, &tmp_prefix).await;
            return None;
        };

        let output = match tokio::time::timeout(Duration::from_secs(45), child.wait_with_output())
            .await
        {
            Ok(Ok(out)) => out,
            Ok(Err(err)) => {
                warn!("yt-dlp download failed for {safe_url}: {err}");
                cleanup_tmp_files(&self.media_cache_dir, &tmp_prefix).await;
                return None;
            }
            Err(_) => {
                warn!("yt-dlp download timed out after 45s for {safe_url}");
                cleanup_tmp_files(&self.media_cache_dir, &tmp_prefix).await;
                return None;
            }
        };

        if !output.status.success() {
            let err_tail = String::from_utf8_lossy(&output.stderr);
            warn!(
                "yt-dlp download exited with {}: {}",
                output.status,
                err_tail.chars().take(200).collect::<String>()
            );
            cleanup_tmp_files(&self.media_cache_dir, &tmp_prefix).await;
            return None;
        }

        let valid_tmp = tokio::fs::metadata(&tmp_m4a)
            .await
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false);
        if !valid_tmp {
            cleanup_tmp_files(&self.media_cache_dir, &tmp_prefix).await;
            return None;
        }

        if let Err(err) = tokio::fs::rename(&tmp_m4a, &final_path).await {
            warn!("Failed to rename cached audio file {:?}: {err}", final_path);
            cleanup_tmp_files(&self.media_cache_dir, &tmp_prefix).await;
            return None;
        }
        cleanup_tmp_files(&self.media_cache_dir, &tmp_prefix).await;
        evict_cache_lru(
            &self.media_cache_dir,
            self.media_cache_max_bytes,
            Some(&final_name),
        );
        Some(self.cache_url_for(&final_name))
    }

    fn cache_url_for(&self, file_name: &str) -> String {
        format!(
            "{}/media/cache/{file_name}",
            self.media_cache_base_url.trim_end_matches('/')
        )
    }

    fn is_bridge_stream_url(&self, safe_url: &str) -> bool {
        let base = self.bridge_url.trim_end_matches('/');
        safe_url == self.bridge_stream_url
            || safe_url == format!("{base}/stream.flac")
            || safe_url == format!("{base}/stream.mp3")
    }

    async fn resolve_stream_url(&self, url: &str) -> (String, Option<String>) {
        let Ok(parsed) = validate_media_url(url) else {
            return (url.to_string(), None);
        };
        let safe_url = url.trim();
        if self.is_bridge_stream_url(safe_url) {
            return (safe_url.to_string(), None);
        }
        let lower_path = parsed.path().to_ascii_lowercase();
        if DIRECT_AUDIO_EXTS
            .iter()
            .any(|ext| *ext != ".m3u8" && lower_path.ends_with(ext))
        {
            return (safe_url.to_string(), None);
        }

        let key = cache_key_for_url(safe_url);
        if let Some(hit_name) = find_cached_media_file(&self.media_cache_dir, &key, true) {
            return (self.cache_url_for(&hit_name), None);
        }

        let Some(yt_dlp) = find_bin("yt-dlp") else {
            return (safe_url.to_string(), None);
        };

        // Step 1: probe metadata
        let info = self.probe_yt_dlp_metadata(&yt_dlp, safe_url).await;
        let detected_title = info
            .as_ref()
            .and_then(|v| v.get("title"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        // Step 2: skip download for live streams or >2h audio
        if let Some(ref meta) = info {
            if should_skip_download(meta) {
                let direct = meta
                    .get("url")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(safe_url)
                    .to_string();
                return (direct, detected_title);
            }
        }

        // Step 3: cache miss -> download and remux to seekable .m4a
        if let Some(cached_url) = self.download_to_cache(&yt_dlp, safe_url, &key).await {
            return (cached_url, detected_title);
        }

        // Fallback: prefer progressive non-HLS format
        if let Some(fallback_url) = self.resolve_progressive_fallback(&yt_dlp, safe_url).await {
            return (fallback_url, detected_title);
        }
        let direct = info
            .as_ref()
            .and_then(|v| v.get("url"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(safe_url)
            .to_string();
        (direct, detected_title)
    }

    pub async fn play_url(&self, url: &str, title: Option<&str>) -> Result<Value> {
        if let Err(err) = validate_media_url(url) {
            return Ok(json!({ "ok": false, "error": err }));
        }
        let safe_url = url.trim();
        if !self.is_bridge_stream_url(safe_url) {
            let settings = self.fetch_playback_settings().await;
            if settings.mode == "browser" {
                let mut res = self
                    .play_browser_audio("start", Some(safe_url), title)
                    .await?;
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("mode".to_string(), json!("browser"));
                }
                return Ok(res);
            }
        }

        self.play_url_via_ma(safe_url, title).await
    }

    async fn play_url_via_ma(&self, safe_url: &str, title: Option<&str>) -> Result<Value> {
        let Some(player_id) = self.resolve_player_id().await else {
            return Ok(json!({ "ok": false, "error": "No available Music Assistant player found" }));
        };
        let (resolved_url, detected_title) = self.resolve_stream_url(safe_url).await;
        self.ma_command(
            "player_queues/play_media",
            json!({
                "queue_id": player_id,
                "media": resolved_url,
                "option": "play",
            }),
        )
        .await?;
        let final_title = title
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or(detected_title)
            .unwrap_or_else(|| safe_url.to_string());
        Ok(json!({
            "ok": true,
            "player_id": player_id,
            "url": resolved_url,
            "title": final_title,
        }))
    }

    pub async fn play_browser_audio(
        &self,
        action: &str,
        url: Option<&str>,
        label: Option<&str>,
    ) -> Result<Value> {
        let act = action.trim().to_ascii_lowercase();
        if act == "stop" {
            let bridge_data: Value = self
                .client
                .post(format!("{}/session/stop", self.bridge_url))
                .send()
                .await?
                .json()
                .await
                .unwrap_or_else(|_| json!({}));
            let ctrl = self.control("stop", None).await?;
            return Ok(json!({
                "ok": true,
                "action": "stop",
                "bridge": bridge_data,
                "player": ctrl,
            }));
        }
        if act != "start" {
            return Ok(json!({
                "ok": false,
                "error": format!("Unsupported action '{action}'; expected start|stop"),
            }));
        }

        let initial_status = self
            .fetch_bridge_status()
            .await
            .unwrap_or_else(|| json!({}));
        let initial_audio_active = initial_status
            .get("audio_active")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let initial_active_url = initial_status
            .get("active_url")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let (mut bridge_data, opened_session): (Value, bool) =
            if let Some(u) = url.map(str::trim).filter(|s| !s.is_empty()) {
                let norm_active = initial_active_url.trim().trim_end_matches('/');
                let norm_req = u.trim_end_matches('/');
                let same_url = !norm_active.is_empty() && norm_active == norm_req;
                if initial_audio_active || same_url {
                    (initial_status.clone(), false)
                } else {
                    let resp = self
                        .client
                        .post(format!("{}/session/open", self.bridge_url))
                        .json(&json!({ "url": u, "label": label.unwrap_or("") }))
                        .send()
                        .await?;
                    if !resp.status().is_success() {
                        let status = resp.status();
                        let txt = resp.text().await.unwrap_or_default();
                        return Ok(json!({
                            "ok": false,
                            "error": format!("Bridge HTTP {status}: {txt}"),
                        }));
                    }
                    (resp.json().await.unwrap_or_else(|_| json!({})), true)
                }
            } else {
                (initial_status.clone(), false)
            };

        let bridge_streaming = bridge_data
            .get("streaming")
            .and_then(|v| v.as_bool())
            .or_else(|| initial_status.get("streaming").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        let existing_player = if bridge_streaming {
            self.ma_player_playing_bridge_stream().await
        } else {
            None
        };
        let (play_res, newly_started) = if let Some(player_id) = existing_player {
            (
                json!({
                    "ok": true,
                    "player_id": player_id,
                    "url": self.bridge_stream_url,
                    "title": label.filter(|s| !s.is_empty()).unwrap_or("Browser Audio"),
                    "already_playing": true,
                }),
                false,
            )
        } else {
            let res = self
                .play_url_via_ma(&self.bridge_stream_url, Some(label.unwrap_or("Browser Audio")))
                .await
                .map_err(|err| {
                    anyhow!(
                        "Failed to start browser audio stream ({}): {err}",
                        self.bridge_stream_url
                    )
                })?;
            (res, true)
        };

        let ok = play_res["ok"].as_bool().unwrap_or(false);
        if (newly_started || opened_session) && ok {
            // shortcut: fixed 400ms wait before re-probing /status; upgrade to stream-ready polling if bridge startup jitter exceeds 400ms
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(fresh) = self.fetch_bridge_status().await {
                bridge_data = fresh;
            }
        }

        let mut out = json!({
            "ok": ok,
            "action": "start",
            "stream_url": self.bridge_stream_url,
            "bridge": bridge_data,
            "player": play_res,
        });
        if bridge_data.get("audio_active").and_then(|v| v.as_bool()) == Some(false) {
            if let Some(obj) = out.as_object_mut() {
                obj.insert(
                    "warning".to_string(),
                    json!("no_browser_audio_detected"),
                );
            }
        }
        Ok(out)
    }

    async fn ma_player_playing_bridge_stream(&self) -> Option<String> {
        if self.bridge_stream_url.is_empty() {
            return None;
        }
        let pid = self.resolve_player_id().await?;
        let Ok(Value::Array(players)) = self.ma_command("players/all", json!({})).await else {
            return None;
        };
        let player = players
            .iter()
            .find(|p| p.get("player_id").and_then(|v| v.as_str()) == Some(pid.as_str()))?;
        let state = player
            .get("state")
            .or_else(|| player.get("playback_state"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !state.eq_ignore_ascii_case("playing") {
            return None;
        }
        let current = player.get("current_media")?;
        let uri = current
            .get("uri")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let orig_uri = current
            .get("custom_data")
            .and_then(|cd| cd.get("original_uri"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if uri.contains(&self.bridge_stream_url) || orig_uri.contains(&self.bridge_stream_url) {
            Some(pid)
        } else {
            None
        }
    }

    pub async fn browser_credentials_find(&self, url: &str) -> Result<Value> {
        let req = self
            .client
            .get(format!("{}/browser/credentials/match", self.bridge_url))
            .query(&[("url", url)]);
        self.browser_credentials_request(req).await
    }

    pub async fn browser_credentials_fill(&self, id: &str, field: &str) -> Result<Value> {
        let req = self
            .client
            .post(format!("{}/browser/credentials/fill", self.bridge_url))
            .json(&json!({ "id": id, "field": field }));
        self.browser_credentials_request(req).await
    }

    pub async fn messengers_list(&self) -> Result<Value> {
        self.core_cast_request(reqwest::Method::GET, "/api/messengers", None)
            .await
    }

    async fn browser_credentials_request(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let mut req = req.timeout(Duration::from_secs(10));
        if !self.admin_token.is_empty() {
            req = req.bearer_auth(&self.admin_token);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| anyhow!("Browser credentials bridge request failed"))?;
        let status = resp.status();
        match resp.json::<Value>().await {
            Ok(data) => Ok(data),
            Err(_) => Ok(json!({
                "ok": false,
                "error": "invalid_bridge_response",
                "status": status.as_u16(),
            })),
        }
    }

    async fn fetch_bridge_status(&self) -> Option<Value> {
        let resp = self
            .client
            .get(format!("{}/status", self.bridge_url))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json::<Value>().await.ok()
    }

    async fn control_browser_bridge(&self, action: &str) -> Result<Value> {
        let resp = self
            .client
            .post(format!("{}/session/control", self.bridge_url))
            .timeout(Duration::from_secs(3))
            .json(&json!({ "action": action }))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            return Ok(json!({
                "ok": false,
                "action": action,
                "source": "browser-audio-bridge",
                "error": format!("Bridge HTTP {status}: {txt}"),
            }));
        }
        let data: Value = resp.json().await.unwrap_or_else(|_| json!({ "ok": true }));
        Ok(json!({
            "ok": data.get("ok").and_then(|v| v.as_bool()).unwrap_or(true),
            "action": action,
            "source": "browser-audio-bridge",
            "bridge": data,
        }))
    }

    async fn resume_ma_with_fallback(&self, player_id: &str) -> Result<()> {
        let play_res = self
            .ma_command_with_timeout(
                "players/cmd/play",
                json!({ "player_id": player_id }),
                Some(Duration::from_secs(18)),
            )
            .await;
        if play_res.is_ok() {
            return Ok(());
        }
        let err = play_res.unwrap_err();
        warn!(
            "players/cmd/play failed for {player_id} ({err}); trying player_queues/play_index fallback"
        );
        let active_queue = self
            .ma_command(
                "player_queues/get_active_queue",
                json!({ "player_id": player_id }),
            )
            .await?;
        let queue_id = active_queue
            .get("queue_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(player_id);
        let queue_item_id = active_queue
            .get("current_item")
            .and_then(|item| item.get("queue_item_id"))
            .filter(|v| !v.is_null())
            .cloned()
            .ok_or_else(|| anyhow!("active queue missing current_item.queue_item_id"))?;
        self.ma_command(
            "player_queues/play_index",
            json!({
                "queue_id": queue_id,
                "index": queue_item_id,
                "seek_position": 0,
            }),
        )
        .await?;
        Ok(())
    }

    async fn clear_core_ducking_target(&self) {
        let url = format!("{}/internal/media/ducking/clear", self.core_internal_url);
        let mut req = self.client.post(&url).timeout(Duration::from_secs(1));
        if !self.admin_token.is_empty() {
            req = req.bearer_auth(&self.admin_token);
        }
        if let Err(err) = req.send().await {
            debug!("Failed to clear core ducking target via {url}: {err}");
        }
    }

    async fn ma_player_is_playing(&self) -> bool {
        let Some(pid) = self.resolve_player_id().await else {
            return false;
        };
        let Ok(Value::Array(players)) = self.ma_command("players/all", json!({})).await else {
            return false;
        };
        players
            .iter()
            .find(|p| p.get("player_id").and_then(|v| v.as_str()) == Some(pid.as_str()))
            .and_then(|p| p.get("state").and_then(|v| v.as_str()))
            .map(|s| s.eq_ignore_ascii_case("playing"))
            .unwrap_or(false)
    }

    pub async fn control(&self, action: &str, value: Option<&Value>) -> Result<Value> {
        let act = action.trim().to_ascii_lowercase();
        let is_playback_action = matches!(
            act.as_str(),
            "pause" | "resume" | "next" | "previous" | "stop"
        );
        if is_playback_action {
            self.clear_core_ducking_target().await;
        }
        let bridge_status = if is_playback_action {
            self.fetch_bridge_status().await
        } else {
            None
        };
        let bridge_streaming = bridge_status
            .as_ref()
            .and_then(|v| v.get("streaming").and_then(|b| b.as_bool()))
            .unwrap_or(false);
        let has_media = bridge_status
            .as_ref()
            .and_then(|v| v.get("has_media").and_then(|b| b.as_bool()))
            .unwrap_or(false);
        let media_paused = bridge_status
            .as_ref()
            .and_then(|v| v.get("media_paused").and_then(|b| b.as_bool()));
        let active_url = bridge_status
            .as_ref()
            .and_then(|v| v.get("active_url").and_then(|s| s.as_str()))
            .unwrap_or("");
        let cast_active = bridge_status
            .as_ref()
            .and_then(|v| v.get("cast_active").and_then(|b| b.as_bool()))
            .unwrap_or(false);
        let cast_only_audio = cast_active
            && bridge_status
                .as_ref()
                .and_then(|v| v.get("cast_audio_output").and_then(|s| s.as_str()))
                .unwrap_or("")
                .eq_ignore_ascii_case("cast");
        let br_ok = bridge_status.is_some();
        let use_browser_control = if bridge_streaming || (br_ok && cast_only_audio && has_media) {
            true
        } else if !br_ok || !is_playback_action {
            false
        } else {
            let has_non_blank_url = !active_url.trim().is_empty()
                && !active_url.trim().eq_ignore_ascii_case("about:blank");
            if (has_media && media_paused.is_some()) || has_non_blank_url {
                let is_browser_mode = self.fetch_playback_settings().await.mode == "browser";
                let ma_playing = self.ma_player_is_playing().await;
                (has_media && media_paused.is_some() && (is_browser_mode || !ma_playing))
                    || (is_browser_mode && has_non_blank_url && !ma_playing)
            } else {
                false
            }
        };

        if use_browser_control {
            match act.as_str() {
                "pause" => {
                    let res = self.control_browser_bridge("pause").await?;
                    if bridge_streaming && !cast_only_audio {
                        if let Some(pid) = self.resolve_player_id().await {
                            let _ = self
                                .ma_command("players/cmd/stop", json!({ "player_id": pid }))
                                .await;
                        }
                    }
                    return Ok(res);
                }
                "next" | "previous" => {
                    return self.control_browser_bridge(&act).await;
                }
                "resume" => {
                    let res = self.control_browser_bridge("resume").await?;
                    let ok = res.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
                    if ok && !bridge_streaming && !cast_only_audio {
                        let _ = self
                            .play_url_via_ma(&self.bridge_stream_url, Some("Browser Audio"))
                            .await;
                    }
                    return Ok(res);
                }
                "stop" => {
                    let bridge_res = self
                        .client
                        .post(format!("{}/session/stop", self.bridge_url))
                        .timeout(Duration::from_secs(3))
                        .send()
                        .await;
                    let bridge_ok = bridge_res
                        .as_ref()
                        .map(|r| r.status().is_success())
                        .unwrap_or(false);
                    let player_id = self.resolve_player_id().await;
                    let ma_ok = if let Some(ref pid) = player_id {
                        self.ma_command("players/cmd/stop", json!({ "player_id": pid }))
                            .await
                            .is_ok()
                    } else {
                        false
                    };
                    return Ok(json!({
                        "ok": bridge_ok || ma_ok,
                        "action": "stop",
                        "bridge_stopped": bridge_ok,
                        "ma_stopped": ma_ok,
                        "player_id": player_id,
                    }));
                }
                _ => {}
            }
        }

        let Some(player_id) = self.resolve_player_id().await else {
            return Ok(json!({ "ok": false, "error": "No available Music Assistant player found" }));
        };
        match act.as_str() {
            "pause" => {
                self.ma_command("players/cmd/pause", json!({ "player_id": player_id }))
                    .await?;
                Ok(json!({ "ok": true, "action": act, "player_id": player_id }))
            }
            "resume" => {
                self.resume_ma_with_fallback(&player_id).await?;
                Ok(json!({ "ok": true, "action": act, "player_id": player_id }))
            }
            "stop" => {
                self.ma_command("players/cmd/stop", json!({ "player_id": player_id }))
                    .await?;
                Ok(json!({ "ok": true, "action": act, "player_id": player_id }))
            }
            "next" => {
                self.ma_command("player_queues/next", json!({ "queue_id": player_id }))
                    .await?;
                Ok(json!({ "ok": true, "action": act, "player_id": player_id }))
            }
            "previous" => {
                self.ma_command("player_queues/previous", json!({ "queue_id": player_id }))
                    .await?;
                Ok(json!({ "ok": true, "action": act, "player_id": player_id }))
            }
            "seek" => {
                let Some(val) = value.filter(|v| !v.is_null()) else {
                    return Ok(json!({ "ok": false, "error": "Missing value for seek" }));
                };
                let pos = value_as_f64(val).unwrap_or(0.0) as i64;
                self.ma_command(
                    "player_queues/seek",
                    json!({ "queue_id": player_id, "position": pos }),
                )
                .await?;
                Ok(json!({ "ok": true, "action": act, "value": pos }))
            }
            "repeat" => {
                let Some(val) = value.filter(|v| !v.is_null()) else {
                    return Ok(json!({ "ok": false, "error": "Missing value for repeat" }));
                };
                let mode = val
                    .as_str()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| val.to_string());
                self.ma_command(
                    "player_queues/repeat",
                    json!({ "queue_id": player_id, "repeat_mode": mode }),
                )
                .await?;
                Ok(json!({ "ok": true, "action": act, "value": mode }))
            }
            "volume" => {
                let Some(val) = value.filter(|v| !v.is_null()) else {
                    return Ok(json!({ "ok": false, "error": "Missing value for volume" }));
                };
                let val_str = val
                    .as_str()
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|| val.to_string());
                let target = if val_str.starts_with('+') || val_str.starts_with('-') {
                    let now = self.now_playing().await;
                    let cur = now.volume.unwrap_or(40);
                    let delta: i32 = val_str.parse().unwrap_or(0);
                    (cur + delta).clamp(0, 100)
                } else {
                    val_str.parse::<f64>().unwrap_or(40.0).round() as i32
                }
                .clamp(0, 100);
                self.ma_command(
                    "players/cmd/volume_set",
                    json!({ "player_id": player_id, "volume_level": target }),
                )
                .await?;
                Ok(json!({
                    "ok": true,
                    "action": "volume",
                    "volume": target,
                    "player_id": player_id,
                }))
            }
            _ => Ok(json!({
                "ok": false,
                "error": format!("Unsupported media_control action '{action}'"),
            })),
        }
    }

    pub async fn now_playing(&self) -> NowPlayingInfo {
        let Some(pid) = self.resolve_player_id().await else {
            return NowPlayingInfo::default();
        };
        let Ok(Value::Array(players)) = self.ma_command("players/all", json!({})).await else {
            return NowPlayingInfo::default();
        };
        let Some(player) = players
            .iter()
            .find(|p| p.get("player_id").and_then(|v| v.as_str()) == Some(pid.as_str()))
        else {
            return NowPlayingInfo::default();
        };
        let current = player.get("current_media").cloned().unwrap_or_else(|| json!({}));
        let mut info = NowPlayingInfo {
            connected: true,
            state: player
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("idle")
                .to_string(),
            source: player
                .get("provider")
                .and_then(|v| v.as_str())
                .unwrap_or("sendspin")
                .to_string(),
            title: current
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            artist: current
                .get("artist")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            position_sec: player.get("elapsed_time").and_then(|v| v.as_f64()),
            duration_sec: current.get("duration").and_then(|v| v.as_f64()),
            volume: player
                .get("volume_level")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            queue_preview: Vec::new(),
            player_id: Some(pid),
        };
        if let Some(br) = self.fetch_bridge_status().await {
            let br_streaming = br.get("streaming").and_then(|v| v.as_bool()).unwrap_or(false);
            let br_has_media = br.get("has_media").and_then(|v| v.as_bool()).unwrap_or(false);
            let ma_idle_or_paused = info.state.eq_ignore_ascii_case("idle")
                || info.state.eq_ignore_ascii_case("paused");
            let ma_empty_track = info.title.is_empty() && info.artist.is_empty();
            let use_bridge_metadata = br_streaming
                || (br_has_media
                    && ma_idle_or_paused
                    && (ma_empty_track || self.fetch_playback_settings().await.mode == "browser"));
            if use_bridge_metadata {
                if let Some(t) = br.get("media_title").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    info.title = t.to_string();
                }
                if let Some(a) = br.get("media_artist").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    info.artist = a.to_string();
                }
                if let Some(paused) = br.get("media_paused").and_then(|v| v.as_bool()) {
                    info.state = if paused { "paused" } else { "playing" }.to_string();
                }
            }
        }
        info
    }
}

pub fn validate_media_url(url: &str) -> Result<Url, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty".to_string());
    }
    if url.starts_with('-') || trimmed.starts_with('-') {
        return Err("URL must not start with '-'".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("Invalid media URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "Unsupported URL scheme '{}'; only http and https are allowed",
            parsed.scheme()
        ));
    }
    if parsed.host_str().is_none() {
        return Err("Media URL must include a host".to_string());
    }
    Ok(parsed)
}

fn value_as_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

fn find_bin(name: &str) -> Option<std::path::PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn cache_key_for_url(url: &str) -> String {
    let normalized = url.trim();
    let digest = Sha256::digest(normalized.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..24].to_string()
}

pub fn should_skip_download(meta: &Value) -> bool {
    let is_live = meta
        .get("is_live")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if is_live {
        return true;
    }
    meta.get("duration")
        .and_then(|v| v.as_f64())
        .is_some_and(|d| d > 7200.0)
}

pub fn find_cached_media_file(
    cache_dir: &Path,
    key: &str,
    touch_mtime: bool,
) -> Option<String> {
    for ext in CACHE_AUDIO_EXTS {
        let file_name = format!("{key}.{ext}");
        let path = cache_dir.join(&file_name);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.is_file() && meta.len() > 0 {
            if touch_mtime {
                if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
                    let _ = file.set_modified(SystemTime::now());
                }
            }
            return Some(file_name);
        }
    }
    None
}

pub fn evict_cache_lru(cache_dir: &Path, max_bytes: u64, protect_file: Option<&str>) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, String, u64, SystemTime)> = Vec::new();
    let mut total_bytes: u64 = 0;

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("tmp_") {
            continue;
        }
        let len = meta.len();
        total_bytes = total_bytes.saturating_add(len);
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        files.push((path, name, len, mtime));
    }

    if total_bytes <= max_bytes {
        return;
    }

    files.sort_by_key(|(_, _, _, mtime)| *mtime);
    for (path, name, len, _) in files {
        if total_bytes <= max_bytes {
            break;
        }
        if protect_file.is_some_and(|p| p == name) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

impl MediaServiceClient {
    async fn core_cast_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        self.core_cast_request_with_timeout(method, path, body, None)
            .await
    }

    async fn core_cast_request_with_timeout(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let url = format!("{}{}", self.core_internal_url.trim_end_matches('/'), path);
        let mut req = self.client.request(method, &url);
        if let Some(dur) = timeout {
            req = req.timeout(dur);
        }
        if !self.admin_token.is_empty() {
            req = req.bearer_auth(&self.admin_token);
        }
        if let Some(payload) = body {
            req = req.json(&payload);
        }
        let resp = req.send().await?;
        let status = resp.status();
        let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        if !status.is_success() && val.get("ok").is_none() {
            return Ok(json!({
                "ok": false,
                "status": status.as_u16(),
                "error": format!("core_http_{}", status.as_u16()),
                "detail": val,
            }));
        }
        Ok(val)
    }

    pub async fn cast_discover_devices(&self, subnet_cidr: Option<&str>) -> Result<Value> {
        let mut payload = serde_json::Map::new();
        if let Some(cidr) = subnet_cidr.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("subnet_cidr".to_string(), Value::String(cidr.to_string()));
        }
        self.core_cast_request_with_timeout(
            reqwest::Method::POST,
            "/api/cast/discover",
            Some(Value::Object(payload)),
            Some(Duration::from_secs(40)),
        )
        .await
    }

    pub async fn cast_list_devices(&self) -> Result<Value> {
        self.core_cast_request(reqwest::Method::GET, "/api/cast/state", None)
            .await
    }

    pub async fn cast_bind_device(
        &self,
        host: &str,
        name: &str,
        aliases: Vec<String>,
        is_default: Option<bool>,
        port: Option<u16>,
    ) -> Result<Value> {
        let mut payload = serde_json::Map::new();
        payload.insert("host".to_string(), Value::String(host.to_string()));
        payload.insert("name".to_string(), Value::String(name.to_string()));
        if !aliases.is_empty() {
            payload.insert("aliases".to_string(), json!(aliases));
        }
        if let Some(def) = is_default {
            payload.insert("is_default".to_string(), Value::Bool(def));
        }
        if let Some(p) = port {
            payload.insert("port".to_string(), json!(p));
        }
        self.core_cast_request(
            reqwest::Method::POST,
            "/api/cast/devices",
            Some(Value::Object(payload)),
        )
        .await
    }

    pub async fn cast_unbind_device(&self, device: &str) -> Result<Value> {
        let encoded: String =
            url::form_urlencoded::byte_serialize(device.trim().as_bytes()).collect();
        let path = format!("/api/cast/devices/{encoded}");
        self.core_cast_request(reqwest::Method::DELETE, &path, None)
            .await
    }

    pub async fn cast_browser_start(
        &self,
        device: Option<&str>,
        resolution: Option<&str>,
        fps: Option<u16>,
        latency_preset: Option<&str>,
        transport: Option<&str>,
        audio_output: Option<&str>,
    ) -> Result<Value> {
        let mut payload = serde_json::Map::new();
        if let Some(d) = device.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("device".to_string(), Value::String(d.to_string()));
        }
        if let Some(r) = resolution.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("resolution".to_string(), Value::String(r.to_string()));
        }
        if let Some(f) = fps {
            payload.insert("fps".to_string(), json!(f));
        }
        if let Some(lp) = latency_preset.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("latency_preset".to_string(), Value::String(lp.to_string()));
        }
        if let Some(t) = transport.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("transport".to_string(), Value::String(t.to_string()));
        }
        if let Some(ao) = audio_output.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("audio_output".to_string(), Value::String(ao.to_string()));
        }
        self.core_cast_request_with_timeout(
            reqwest::Method::POST,
            "/api/cast/start",
            Some(Value::Object(payload)),
            Some(Duration::from_secs(40)),
        )
        .await
    }

    pub async fn cast_browser_stop(&self) -> Result<Value> {
        self.core_cast_request(reqwest::Method::POST, "/api/cast/stop", Some(json!({})))
            .await
    }

    pub async fn cast_update_stream_settings(
        &self,
        resolution: Option<&str>,
        fps: Option<u16>,
        latency_preset: Option<&str>,
        transport: Option<&str>,
        audio_output: Option<&str>,
        silent_audio_fallback: Option<bool>,
    ) -> Result<Value> {
        let mut payload = serde_json::Map::new();
        if let Some(r) = resolution.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("resolution".to_string(), Value::String(r.to_string()));
        }
        if let Some(f) = fps {
            payload.insert("fps".to_string(), json!(f));
        }
        if let Some(lp) = latency_preset.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("latency_preset".to_string(), Value::String(lp.to_string()));
        }
        if let Some(t) = transport.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("transport".to_string(), Value::String(t.to_string()));
        }
        if let Some(ao) = audio_output.map(str::trim).filter(|s| !s.is_empty()) {
            payload.insert("audio_output".to_string(), Value::String(ao.to_string()));
        }
        if let Some(s) = silent_audio_fallback {
            payload.insert("silent_audio_fallback".to_string(), Value::Bool(s));
        }
        self.core_cast_request(
            reqwest::Method::POST,
            "/api/cast/settings",
            Some(Value::Object(payload)),
        )
        .await
    }

    pub async fn station_led_get(&self, include_source: bool) -> Result<Value> {
        let path = format!("/api/station/led/catalog?include_source={include_source}");
        let mut resp = self
            .core_cast_request(reqwest::Method::GET, &path, None)
            .await?;
        if !include_source {
            if let Some(effects) = resp.get_mut("effects").and_then(Value::as_array_mut) {
                for item in effects {
                    if let Some(obj) = item.as_object_mut() {
                        obj.remove("source");
                    }
                }
            }
        }
        Ok(resp)
    }

    pub async fn station_led_set(&self, args: &Value) -> Result<Value> {
        let mut payload = serde_json::Map::new();
        if let Some(on) = args.get("on").and_then(Value::as_bool) {
            payload.insert("on".to_string(), Value::Bool(on));
        }
        if let Some(b) = args.get("brightness").and_then(Value::as_f64) {
            payload.insert("brightness".to_string(), json!(b));
        }
        if let Some(rgb_val) = args.get("rgb") {
            let rgb = match parse_led_rgb(rgb_val) {
                Ok(v) => v,
                Err(msg) => return Ok(json!({ "ok": false, "error": msg })),
            };
            payload.insert("rgb".to_string(), json!(rgb));
        }
        if let Some(fx) = args
            .get("effect")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            payload.insert("effect".to_string(), Value::String(fx.to_string()));
        }
        if let Some(sp) = args.get("led_speed").and_then(Value::as_f64) {
            payload.insert("led_speed".to_string(), json!(sp));
        }
        if let Some(vars) = args.get("vars") {
            if !vars.is_object() {
                return Ok(json!({ "ok": false, "error": "vars must be a JSON object" }));
            }
            payload.insert("vars".to_string(), vars.clone());
        }
        if let Some(vi) = args.get("voice_indication").and_then(Value::as_bool) {
            payload.insert("voice_indication".to_string(), Value::Bool(vi));
        }
        if let Some(mv) = args
            .get("music_visualization")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            payload.insert(
                "music_visualization".to_string(),
                Value::String(mv.to_string()),
            );
        }
        if payload.is_empty() {
            return Ok(json!({
                "ok": false,
                "error": "Provide at least one LED field to update (on, brightness, rgb, effect, led_speed, vars, voice_indication, or music_visualization)"
            }));
        }
        self.core_cast_request(
            reqwest::Method::POST,
            "/api/station/led",
            Some(Value::Object(payload)),
        )
        .await
    }

    pub async fn station_led_effect(
        &self,
        action: &str,
        id: &str,
        source: Option<&str>,
    ) -> Result<Value> {
        if let Err(msg) = validate_led_effect_id(id) {
            return Ok(json!({ "ok": false, "error": msg }));
        }
        match action {
            "upsert" => {
                let Some(src) = source.filter(|s| !s.trim().is_empty()) else {
                    return Ok(json!({
                        "ok": false,
                        "error": "Missing required argument 'source' for action='upsert'"
                    }));
                };
                self.core_cast_request(
                    reqwest::Method::PUT,
                    &format!("/api/station/led/effects/{id}"),
                    Some(json!({ "source": src })),
                )
                .await
            }
            "delete" => {
                self.core_cast_request(
                    reqwest::Method::DELETE,
                    &format!("/api/station/led/effects/{id}"),
                    None,
                )
                .await
            }
            "reset_vars" => {
                self.core_cast_request(
                    reqwest::Method::DELETE,
                    &format!("/api/station/led/effects/{id}/vars"),
                    None,
                )
                .await
            }
            other => Ok(json!({
                "ok": false,
                "error": format!("Unsupported action '{other}': expected 'upsert', 'delete', or 'reset_vars'")
            })),
        }
    }
}

fn validate_led_effect_id(id: &str) -> std::result::Result<(), String> {
    if id.is_empty() || id.len() > 32 {
        return Err("effect id must be 1..=32 ASCII characters ([A-Za-z0-9_-])".to_string());
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("effect id may only contain [A-Za-z0-9_-]".to_string());
    }
    Ok(())
}

fn parse_led_rgb(val: &Value) -> std::result::Result<[f64; 3], String> {
    if let Some(s) = val.as_str() {
        let bytes = s.trim().as_bytes();
        if bytes.len() != 7 || bytes[0] != b'#' {
            return Err("rgb hex string must be '#RRGGBB'".to_string());
        }
        let hex_byte = |hi: u8, lo: u8| -> Option<u8> {
            let h = (hi as char).to_digit(16)?;
            let l = (lo as char).to_digit(16)?;
            Some(((h << 4) | l) as u8)
        };
        let r = hex_byte(bytes[1], bytes[2])
            .ok_or_else(|| "rgb hex string must be '#RRGGBB'".to_string())?;
        let g = hex_byte(bytes[3], bytes[4])
            .ok_or_else(|| "rgb hex string must be '#RRGGBB'".to_string())?;
        let b = hex_byte(bytes[5], bytes[6])
            .ok_or_else(|| "rgb hex string must be '#RRGGBB'".to_string())?;
        return Ok([r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0]);
    }
    if let Some(arr) = val.as_array() {
        if arr.len() != 3 {
            return Err("rgb array must contain exactly 3 numbers in 0.0..=1.0".to_string());
        }
        let mut out = [0.0f64; 3];
        for (i, item) in arr.iter().enumerate() {
            let Some(n) = item.as_f64() else {
                return Err("rgb array components must be numbers in 0.0..=1.0".to_string());
            };
            if !n.is_finite() || !(0.0..=1.0).contains(&n) {
                return Err("rgb array components must be between 0.0 and 1.0".to_string());
            }
            out[i] = n;
        }
        return Ok(out);
    }
    Err("rgb must be '#RRGGBB' or [r, g, b] in 0.0..=1.0".to_string())
}

async fn cleanup_tmp_files(cache_dir: &Path, tmp_prefix: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(cache_dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with(tmp_prefix) {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_cache_lru_eviction_keeps_newest() {
        let dir = tempfile::tempdir().unwrap();
        let oldest = dir.path().join("oldest.m4a");
        let middle = dir.path().join("middle.m4a");
        let newest = dir.path().join("newest.m4a");

        std::fs::write(&oldest, vec![1u8; 60]).unwrap();
        std::fs::write(&middle, vec![2u8; 60]).unwrap();
        std::fs::write(&newest, vec![3u8; 60]).unwrap();

        let now = SystemTime::now();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&oldest)
            .unwrap()
            .set_modified(now - Duration::from_secs(300))
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&middle)
            .unwrap()
            .set_modified(now - Duration::from_secs(150))
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&newest)
            .unwrap()
            .set_modified(now)
            .unwrap();

        // Total = 180 bytes; max = 120 bytes -> oldest (60B) evicted, middle+newest kept
        evict_cache_lru(dir.path(), 120, Some("newest.m4a"));
        assert!(!oldest.exists());
        assert!(middle.exists());
        assert!(newest.exists());

        // Even if max_bytes < newest.len(), protected newest file is never deleted
        evict_cache_lru(dir.path(), 10, Some("newest.m4a"));
        assert!(!middle.exists());
        assert!(newest.exists());
    }

    #[tokio::test]
    async fn test_cache_hit_avoids_download_and_skips_live() {
        let dir = tempfile::tempdir().unwrap();
        let url = "https://soundcloud.com/artist/track-123";
        let key = cache_key_for_url(url);
        let cached_file = format!("{key}.m4a");
        std::fs::write(dir.path().join(&cached_file), b"cached-audio-bytes").unwrap();

        let svc = MediaServiceClient::new(
            "http://127.0.0.1:9999".to_string(),
            "tok".to_string(),
            "Station".to_string(),
            "http://127.0.0.1:9998".to_string(),
            String::new(),
        )
        .unwrap()
        .with_media_cache(
            dir.path().to_path_buf(),
            1024 * 1024,
            "http://engram-core:8095".to_string(),
        );

        let (resolved, _) = svc.resolve_stream_url(url).await;
        assert_eq!(
            resolved,
            format!("http://engram-core:8095/media/cache/{cached_file}")
        );

        assert!(should_skip_download(&json!({ "is_live": true, "duration": 120.0 })));
        assert!(should_skip_download(&json!({ "is_live": false, "duration": 7201.0 })));
        assert!(!should_skip_download(&json!({ "is_live": false, "duration": 300.0 })));
    }

    #[tokio::test]
    async fn test_media_routing_link_vs_browser_mode_and_controls() {
        use axum::{
            extract::State as AxumState,
            routing::{get, post},
            Json as AxumJson, Router,
        };
        use std::sync::{Arc, Mutex as StdMutex};
        use tokio::net::TcpListener;

        #[derive(Default)]
        struct MockState {
            mode: String,
            service: String,
            service_url: Option<String>,
            ma_commands: Vec<String>,
            ma_played_urls: Vec<String>,
            bridge_opened_urls: Vec<String>,
            bridge_controls: Vec<String>,
            bridge_stopped: usize,
        }

        let st = Arc::new(StdMutex::new(MockState {
            mode: "link".to_string(),
            service: "youtube_music".to_string(),
            service_url: Some("https://music.youtube.com".to_string()),
            ..Default::default()
        }));

        let app = Router::new()
            .route(
                "/internal/media/playback-mode",
                get(|AxumState(s): AxumState<Arc<StdMutex<MockState>>>| async move {
                    let g = s.lock().unwrap();
                    AxumJson(json!({
                        "ok": true,
                        "mode": g.mode,
                        "browser_music_service": g.service,
                        "service_url": g.service_url,
                    }))
                }),
            )
            .route(
                "/api",
                post(
                    |AxumState(s): AxumState<Arc<StdMutex<MockState>>>,
                     AxumJson(body): AxumJson<Value>| async move {
                        let cmd = body["command"].as_str().unwrap_or("").to_string();
                        let mut g = s.lock().unwrap();
                        g.ma_commands.push(cmd.clone());
                        match cmd.as_str() {
                            "players/all" => AxumJson(json!([{
                                "player_id": "station-1",
                                "display_name": "Station",
                                "available": true,
                                "state": "idle",
                                "volume_level": 40
                            }])),
                            "music/search" => AxumJson(json!({
                                "tracks": [{ "uri": "library://track/1", "name": "Test Track" }]
                            })),
                            "player_queues/play_media" => {
                                if let Some(u) = body["args"]["media"].as_str() {
                                    g.ma_played_urls.push(u.to_string());
                                }
                                AxumJson(json!({ "ok": true }))
                            }
                            _ => AxumJson(json!({ "ok": true })),
                        }
                    },
                ),
            )
            .route(
                "/status",
                get(|AxumState(s): AxumState<Arc<StdMutex<MockState>>>| async move {
                    let active_url = s
                        .lock()
                        .unwrap()
                        .bridge_opened_urls
                        .last()
                        .cloned()
                        .unwrap_or_default();
                    AxumJson(json!({
                        "ok": true,
                        "streaming": false,
                        "has_media": false,
                        "active_url": active_url
                    }))
                }),
            )
            .route(
                "/session/open",
                post(
                    |AxumState(s): AxumState<Arc<StdMutex<MockState>>>,
                     AxumJson(body): AxumJson<Value>| async move {
                        let url = body["url"].as_str().unwrap_or("").to_string();
                        s.lock().unwrap().bridge_opened_urls.push(url.clone());
                        AxumJson(json!({ "ok": true, "active_url": url }))
                    },
                ),
            )
            .route(
                "/session/control",
                post(
                    |AxumState(s): AxumState<Arc<StdMutex<MockState>>>,
                     AxumJson(body): AxumJson<Value>| async move {
                        let act = body["action"].as_str().unwrap_or("").to_string();
                        s.lock().unwrap().bridge_controls.push(act.clone());
                        AxumJson(json!({ "ok": true, "action": act }))
                    },
                ),
            )
            .route(
                "/session/stop",
                post(|AxumState(s): AxumState<Arc<StdMutex<MockState>>>| async move {
                    s.lock().unwrap().bridge_stopped += 1;
                    AxumJson(json!({ "ok": true }))
                }),
            )
            .with_state(Arc::clone(&st));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let client = MediaServiceClient::new(
            base.clone(),
            "ma-tok".to_string(),
            "Station".to_string(),
            base.clone(),
            format!("{base}/stream.mp3"),
        )
        .unwrap()
        .with_core_auth(base.clone(), "admin-tok".to_string());

        // 1. Link mode: search_and_play uses Music Assistant
        let res = client
            .search_and_play("lofi", "track", "auto")
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(st.lock().unwrap().ma_played_urls, vec!["library://track/1"]);

        // 2. Switch to browser mode
        {
            let mut g = st.lock().unwrap();
            g.mode = "browser".to_string();
            g.ma_commands.clear();
            g.ma_played_urls.clear();
        }

        // search_and_play returns structured use_agent_browser instruction
        let res = client
            .search_and_play("lofi", "track", "auto")
            .await
            .unwrap();
        assert_eq!(res["ok"], false);
        assert_eq!(res["mode"], "browser");
        assert_eq!(res["action_required"], "use_agent_browser");
        assert_eq!(res["preferred_service"], "youtube_music");
        assert_eq!(res["preferred_service_url"], "https://music.youtube.com");
        assert!(st.lock().unwrap().ma_commands.is_empty());

        // play_url opens in browser-audio-bridge and plays bridge_stream_url on MA without recursion
        let res = client
            .play_url("https://music.youtube.com/watch?v=abc", Some("LoFi"))
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["mode"], "browser");
        {
            let g = st.lock().unwrap();
            assert_eq!(
                g.bridge_opened_urls,
                vec!["https://music.youtube.com/watch?v=abc"]
            );
            assert_eq!(g.ma_played_urls, vec![format!("{base}/stream.mp3")]);
        }

        // media_control in browser mode routes pause/next to /session/control, stop to both, volume to MA,
        // and resume when streaming=false also reconnects bridge_stream_url in MA
        let pause_res = client.control("pause", None).await.unwrap();
        assert_eq!(pause_res["ok"], true);
        st.lock().unwrap().ma_played_urls.clear();
        let resume_res = client.control("resume", None).await.unwrap();
        assert_eq!(resume_res["ok"], true);
        let stop_res = client.control("stop", None).await.unwrap();
        assert_eq!(stop_res["ok"], true);
        let vol_res = client.control("volume", Some(&json!(55))).await.unwrap();
        assert_eq!(vol_res["ok"], true);
        {
            let g = st.lock().unwrap();
            assert_eq!(g.bridge_controls, vec!["pause", "resume"]);
            assert_eq!(g.ma_played_urls, vec![format!("{base}/stream.mp3")]);
            assert_eq!(g.bridge_stopped, 1);
            assert!(g.ma_commands.contains(&"players/cmd/volume_set".to_string()));
        }

        srv.abort();
    }

    #[tokio::test]
    async fn test_mcp_control_clears_core_ducking_and_skips_stream_reconnect_when_casting() {
        use axum::{
            extract::State as AxumState,
            routing::{get, post},
            Json as AxumJson, Router,
        };
        use std::sync::{Arc, Mutex as StdMutex};
        use tokio::net::TcpListener;

        #[derive(Default)]
        struct CastMockState {
            ducking_clears: usize,
            bridge_controls: Vec<String>,
            ma_played_urls: Vec<String>,
        }

        let st = Arc::new(StdMutex::new(CastMockState::default()));
        let app = Router::new()
            .route(
                "/internal/media/ducking/clear",
                post(|AxumState(s): AxumState<Arc<StdMutex<CastMockState>>>| async move {
                    s.lock().unwrap().ducking_clears += 1;
                    AxumJson(json!({ "ok": true }))
                }),
            )
            .route(
                "/internal/media/playback-mode",
                get(|| async { AxumJson(json!({ "mode": "link" })) }),
            )
            .route(
                "/status",
                get(|| async {
                    AxumJson(json!({
                        "ok": true,
                        "streaming": false,
                        "has_media": true,
                        "media_paused": true,
                        "cast_active": true,
                        "cast_audio_output": "cast"
                    }))
                }),
            )
            .route(
                "/session/control",
                post(
                    |AxumState(s): AxumState<Arc<StdMutex<CastMockState>>>,
                     AxumJson(body): AxumJson<Value>| async move {
                        let act = body["action"].as_str().unwrap_or("").to_string();
                        s.lock().unwrap().bridge_controls.push(act.clone());
                        AxumJson(json!({ "ok": true, "action": act }))
                    },
                ),
            )
            .route(
                "/api",
                post(
                    |AxumState(s): AxumState<Arc<StdMutex<CastMockState>>>,
                     AxumJson(body): AxumJson<Value>| async move {
                        let cmd = body["command"].as_str().unwrap_or("");
                        if cmd == "player_queues/play_media" {
                            if let Some(u) = body["args"]["media"].as_str() {
                                s.lock().unwrap().ma_played_urls.push(u.to_string());
                            }
                        }
                        AxumJson(json!({ "ok": true }))
                    },
                ),
            )
            .with_state(Arc::clone(&st));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let client = MediaServiceClient::new(
            base.clone(),
            "ma-tok".to_string(),
            "Station".to_string(),
            base.clone(),
            format!("{base}/stream.mp3"),
        )
        .unwrap()
        .with_core_auth(base.clone(), "admin-tok".to_string());

        let pause_res = client.control("pause", None).await.unwrap();
        assert_eq!(pause_res["ok"], true);
        let resume_res = client.control("resume", None).await.unwrap();
        assert_eq!(resume_res["ok"], true);

        {
            let g = st.lock().unwrap();
            assert_eq!(g.ducking_clears, 2);
            assert_eq!(g.bridge_controls, vec!["pause", "resume"]);
            assert!(
                g.ma_played_urls.is_empty(),
                "must not reconnect stream.mp3 when cast_audio_output=cast"
            );
        }

        srv.abort();
    }

    #[tokio::test]
    async fn test_mcp_unified_browser_control_routing_empty_vs_opaque_tab() {
        use axum::{
            extract::State as AxumState,
            routing::{get, post},
            Json as AxumJson, Router,
        };
        use std::sync::{Arc, Mutex as StdMutex};
        use tokio::net::TcpListener;

        #[derive(Default)]
        struct RouteMockState {
            ma_state: String,
            active_url: String,
            ma_commands: Vec<String>,
            bridge_controls: Vec<String>,
        }

        let st = Arc::new(StdMutex::new(RouteMockState {
            ma_state: "playing".to_string(),
            active_url: String::new(),
            ..Default::default()
        }));

        let app = Router::new()
            .route(
                "/internal/media/ducking/clear",
                post(|| async { AxumJson(json!({ "ok": true })) }),
            )
            .route(
                "/internal/media/playback-mode",
                get(|| async { AxumJson(json!({ "mode": "browser" })) }),
            )
            .route(
                "/status",
                get(|AxumState(s): AxumState<Arc<StdMutex<RouteMockState>>>| async move {
                    let active_url = s.lock().unwrap().active_url.clone();
                    AxumJson(json!({
                        "ok": true,
                        "streaming": false,
                        "has_media": false,
                        "active_url": active_url
                    }))
                }),
            )
            .route(
                "/session/control",
                post(
                    |AxumState(s): AxumState<Arc<StdMutex<RouteMockState>>>,
                     AxumJson(body): AxumJson<Value>| async move {
                        let act = body["action"].as_str().unwrap_or("").to_string();
                        s.lock().unwrap().bridge_controls.push(act.clone());
                        AxumJson(json!({ "ok": true, "action": act }))
                    },
                ),
            )
            .route(
                "/api",
                post(
                    |AxumState(s): AxumState<Arc<StdMutex<RouteMockState>>>,
                     AxumJson(body): AxumJson<Value>| async move {
                        let cmd = body["command"].as_str().unwrap_or("").to_string();
                        let mut g = s.lock().unwrap();
                        g.ma_commands.push(cmd.clone());
                        if cmd == "players/all" {
                            AxumJson(json!([{
                                "player_id": "station-1",
                                "display_name": "Station",
                                "available": true,
                                "state": g.ma_state
                            }]))
                        } else {
                            AxumJson(json!({ "ok": true }))
                        }
                    },
                ),
            )
            .with_state(Arc::clone(&st));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base = format!("http://{addr}");
        let client = MediaServiceClient::new(
            base.clone(),
            "ma-tok".to_string(),
            "Station".to_string(),
            base.clone(),
            format!("{base}/stream.mp3"),
        )
        .unwrap()
        .with_core_auth(base.clone(), "admin-tok".to_string());

        // 1. mode == "browser" + empty browser + MA playing -> routes to MA
        let res = client.control("pause", None).await.unwrap();
        assert_eq!(res["ok"], true);
        {
            let g = st.lock().unwrap();
            assert!(g.bridge_controls.is_empty());
            assert!(g.ma_commands.contains(&"players/cmd/pause".to_string()));
        }

        // 2. mode == "browser" + non-empty active_url + has_media == false + !ma_playing -> routes to browser
        {
            let mut g = st.lock().unwrap();
            g.ma_commands.clear();
            g.bridge_controls.clear();
            g.ma_state = "idle".to_string();
            g.active_url = "https://example.com/player".to_string();
        }
        let res = client.control("pause", None).await.unwrap();
        assert_eq!(res["ok"], true);
        {
            let g = st.lock().unwrap();
            assert_eq!(g.bridge_controls, vec!["pause"]);
            assert!(!g.ma_commands.contains(&"players/cmd/pause".to_string()));
        }

        srv.abort();
    }

    #[tokio::test]
    async fn test_default_flac_stream_url_and_mp3_fallback_validation() {
        assert!(validate_media_url("http://browser-audio-bridge:8098/stream.flac").is_ok());
        assert!(validate_media_url("http://browser-audio-bridge:8098/stream.mp3").is_ok());

        let svc = MediaServiceClient::new(
            "http://127.0.0.1:9999".to_string(),
            "tok".to_string(),
            "Station".to_string(),
            "http://browser-audio-bridge:8098".to_string(),
            String::new(),
        )
        .unwrap();
        assert_eq!(
            svc.bridge_stream_url,
            "http://browser-audio-bridge:8098/stream.flac"
        );
        assert!(svc.is_bridge_stream_url("http://browser-audio-bridge:8098/stream.flac"));
        assert!(svc.is_bridge_stream_url("http://browser-audio-bridge:8098/stream.mp3"));

        let (resolved_flac, title_flac) = svc
            .resolve_stream_url("http://browser-audio-bridge:8098/stream.flac")
            .await;
        assert_eq!(resolved_flac, "http://browser-audio-bridge:8098/stream.flac");
        assert!(title_flac.is_none());

        let (resolved_mp3, title_mp3) = svc
            .resolve_stream_url("http://browser-audio-bridge:8098/stream.mp3")
            .await;
        assert_eq!(resolved_mp3, "http://browser-audio-bridge:8098/stream.mp3");
        assert!(title_mp3.is_none());
    }
}
