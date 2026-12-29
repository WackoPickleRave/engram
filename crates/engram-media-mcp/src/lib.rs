pub mod ma_client;
pub mod music_knowledge;

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::ma_client::MediaServiceClient;
use crate::music_knowledge::types::{SimilarTarget, SimilarityDiversity};
use crate::music_knowledge::{MusicKnowledgeConfig, MusicKnowledgeService};

pub const SERVER_NAME: &str = "engram-media-mcp";
pub const SERVER_VERSION: &str = "0.1.0";
pub const PROTOCOL_VERSION: &str = "2024-11-05";

pub fn tools_spec() -> Value {
    json!([
        {
            "name": "media_search_and_play",
            "description": "Search and play a track, album, playlist, radio, or podcast on Yandex Station 2 via Music Assistant.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query in Russian or English" },
                    "media_type": {
                        "type": "string",
                        "enum": ["track", "album", "playlist", "radio", "podcast"],
                        "default": "track"
                    },
                    "source": { "type": "string", "default": "any" },
                    "queue_mode": {
                        "type": "string",
                        "enum": ["play", "add", "next"],
                        "default": "play",
                        "description": "Queue behavior in Music Assistant: 'play' (default, start immediately), 'add' (append to queue), or 'next' (play right after current track)."
                    }
                },
                "required": ["query"]
            }
        },
        {
            "name": "media_play_url",
            "description": "Play a direct audio stream or webpage URL (resolved via yt-dlp) on Station 2.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" },
                    "title": { "type": "string" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "media_play_browser_audio",
            "description": "Start or stop Browser Audio Bridge Chromium playback routed to Music Assistant / Sendspin.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["start", "stop"] },
                    "url": {
                        "type": "string",
                        "description": "Optional URL to open in Browser Audio Bridge. Omit when the page is already open via agent-browser so it does not spawn a duplicate tab."
                    },
                    "label": { "type": "string" }
                },
                "required": ["action"]
            }
        },
        {
            "name": "browser_credentials_find",
            "description": "Find saved logins and account notes for a URL or domain in the shared browser's credentials vault.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": { "type": "string" }
                },
                "required": ["url"]
            }
        },
        {
            "name": "browser_credentials_fill",
            "description": "Fill a saved credential in the shared browser: focus the field first via agent-browser focus @eN (or agent-browser click @eN); field=password also submits the form (Enter) and clears the field afterwards.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "field": { "type": "string", "enum": ["login", "password"] }
                },
                "required": ["id", "field"]
            }
        },
        {
            "name": "messengers_list",
            "description": "List configured messengers (name, URL, optional note) from the ENGRAM admin panel. Read-only: messengers may only be read, never written to or modified.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "media_control",
            "description": "Control current playback and volume on Station 2.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["pause", "resume", "stop", "next", "previous", "seek", "repeat", "volume"]
                    },
                    "value": { "type": ["string", "number", "null"] }
                },
                "required": ["action"]
            }
        },
        {
            "name": "media_now_playing",
            "description": "Return current playback state, track, source, volume, position, and queue.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "music_artist_profile",
            "description": "Look up comprehensive music encyclopedia info for an artist or band (MusicBrainz + ListenBrainz + optional Last.fm): origin, active years, genres/tags, band members & collaborations, key studio releases, representative tracks, and similar artists.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "artist": { "type": "string", "description": "Artist or band name (Russian or English) or MusicBrainz MBID" },
                    "include_similar": { "type": "boolean", "default": true },
                    "include_top_tracks": { "type": "boolean", "default": true },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20, "default": 8 }
                },
                "required": ["artist"]
            }
        },
        {
            "name": "music_find_similar",
            "description": "Find similar tracks and/or artists based on a seed artist, seed track, or whatever is currently playing on Station 2 (use_now_playing=true). Powered by ListenBrainz collaborative-filtering graphs (including MLHD+), MusicBrainz tags, and optional Last.fm.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "artist": { "type": "string", "description": "Seed artist name (Russian or English) or MBID" },
                    "track": { "type": "string", "description": "Optional seed track title for track-level similarity" },
                    "use_now_playing": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true and artist/track are omitted, automatically use the track currently playing on Station 2"
                    },
                    "target": {
                        "type": "string",
                        "enum": ["both", "tracks", "artists"],
                        "default": "both"
                    },
                    "diversity": {
                        "type": "string",
                        "enum": ["close", "balanced", "discovery"],
                        "default": "balanced",
                        "description": "'close' for tight neighbors, 'balanced' (default), or 'discovery' for deeper/less obvious finds"
                    },
                    "exclude_artists": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of artist names to exclude"
                    },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 25, "default": 10 }
                }
            }
        },
        {
            "name": "music_explore_style",
            "description": "Explore a music style, genre, subgenre, or mood (Russian or English). Returns canonical tags, related substyles, iconic archetype artist examples (ideal for offering 2-3 quick voice examples to clarify taste), and ready-to-play diverse tracks.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "style": { "type": "string", "description": "Genre, subgenre, or style description in Russian or English (e.g. 'пост-панк', 'trip hop', 'синтвейв', 'спокойный джаз')" },
                    "mood": { "type": "string", "description": "Optional mood or vibe modifier (e.g. 'мрачный', 'меланхоличный', 'бодрый', 'для работы')" },
                    "language_or_region": { "type": "string", "description": "Optional language or country hint (e.g. 'ru', 'en', 'jp', 'gb', 'us')" },
                    "exclude_artists": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of artist names to avoid"
                    },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20, "default": 8 }
                },
                "required": ["style"]
            }
        },
        {
            "name": "cast_discover_devices",
            "description": "Scan the local network for Google Cast / Chromecast / Android TV devices.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "subnet_cidr": {
                        "type": "string",
                        "description": "Optional RFC1918 /24 subnet CIDR (e.g. 192.168.1.0/24)"
                    }
                }
            }
        },
        {
            "name": "cast_list_devices",
            "description": "List bound Google Cast devices, default device, active cast session, and unified stream settings.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "cast_bind_device",
            "description": "Bind or update a Google Cast receiver (TV, projector, monitor, media box, smart display) by LAN IP and name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": { "type": "string", "description": "RFC1918 LAN IPv4 address of the Cast receiver" },
                    "name": { "type": "string", "description": "Human-friendly device name (e.g. Экран в гостиной)" },
                    "aliases": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional voice aliases (e.g. экран, проектор, телевизор)"
                    },
                    "is_default": { "type": "boolean" },
                    "port": { "type": "integer", "minimum": 1, "maximum": 65535 }
                },
                "required": ["host", "name"]
            }
        },
        {
            "name": "cast_unbind_device",
            "description": "Unbind a Google Cast receiver by id or name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Device id or name" }
                },
                "required": ["device"]
            }
        },
        {
            "name": "cast_browser_start",
            "description": "Start Google Cast stream of the ENGRAM browser to any external Cast receiver (TV, projector, monitor, media box). By default audio_output='station' keeps audio on Station 2; audio_output='cast' sends browser audio into the Cast stream instead of duplicating on Station 2.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "Device id, name, alias, or LAN IP (defaults to bound default device)" },
                    "resolution": { "type": "string", "enum": ["1080p", "720p"] },
                    "fps": { "type": "integer", "minimum": 15, "maximum": 60 },
                    "latency_preset": { "type": "string", "enum": ["ultra_low", "balanced", "compatible"] },
                    "transport": { "type": "string", "enum": ["auto", "fmp4", "hls"] },
                    "audio_output": {
                        "type": "string",
                        "enum": ["station", "cast"],
                        "description": "Audio output target: 'station' (default, audio stays on Station 2) or 'cast' (audio transmitted in Cast stream instead of Station 2)"
                    }
                }
            }
        },
        {
            "name": "cast_browser_stop",
            "description": "Stop active Google Cast browser stream on external receiver (browser and Station 2 audio keep running).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "cast_update_stream_settings",
            "description": "Update unified stream settings shared between Admin noVNC and Google Cast (restarts active Cast stream cleanly). Use audio_output='cast' to route browser audio into the Cast stream (without duplicating on Station 2) or 'station' to keep audio on Station 2.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "resolution": { "type": "string", "enum": ["1080p", "720p"] },
                    "fps": { "type": "integer", "minimum": 15, "maximum": 60 },
                    "latency_preset": { "type": "string", "enum": ["ultra_low", "balanced", "compatible"] },
                    "transport": { "type": "string", "enum": ["auto", "fmp4", "hls"] },
                    "audio_output": {
                        "type": "string",
                        "enum": ["station", "cast"],
                        "description": "Audio output target: 'station' (audio on Station 2) or 'cast' (audio in Cast stream)"
                    },
                    "silent_audio_fallback": { "type": "boolean" }
                }
            }
        },
        {
            "name": "station_led_get",
            "description": "Get Station 2 LED panel state, active effect, and available built-in/custom effects with their customizable parameter schemas and current vars (omits JS source unless include_source=true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "include_source": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include JavaScript source code for every effect (default false to keep responses compact)."
                    }
                }
            }
        },
        {
            "name": "station_led_set",
            "description": "Control Station 2 LED panel: power, brightness (0..1), base RGB color ('#RRGGBB' or [r,g,b] in 0..1), active effect, speed (0.25..4.0), per-effect vars (JSON object for recoloring/tuning any built-in or custom effect), voice indication, and music visualization.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "on": { "type": "boolean" },
                    "brightness": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                    "rgb": {
                        "oneOf": [
                            { "type": "string", "description": "Hex color '#RRGGBB'" },
                            {
                                "type": "array",
                                "items": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                                "minItems": 3,
                                "maxItems": 3
                            }
                        ],
                        "description": "Base panel color as '#RRGGBB' or [r, g, b] floats in 0.0..=1.0"
                    },
                    "effect": { "type": "string", "description": "Effect id (e.g. 'None', 'Candle', 'Fire', 'Matrix', or a custom effect id)" },
                    "led_speed": { "type": "number", "minimum": 0.25, "maximum": 4.0 },
                    "vars": {
                        "type": "object",
                        "description": "Per-effect parameter overrides matching the effect's schema (e.g. {\"color\": \"#0088ff\"})"
                    },
                    "voice_indication": { "type": "boolean" },
                    "music_visualization": { "type": "string" }
                }
            }
        },
        {
            "name": "station_led_effect",
            "description": "Manage Station 2 dynamic LED effects: create/update a custom JS effect (action='upsert'), delete a custom effect (action='delete'), or reset an effect's customized vars back to defaults (action='reset_vars').",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["upsert", "delete", "reset_vars"]
                    },
                    "id": {
                        "type": "string",
                        "description": "Effect id (1..=32 ASCII chars matching [A-Za-z0-9_-])"
                    },
                    "source": {
                        "type": "string",
                        "description": "JavaScript effect source exporting { meta, schema, setup?, render(ctx, vars, state, LEDS, out) } (required for action='upsert')"
                    }
                },
                "required": ["action", "id"]
            }
        }
    ])
}

#[derive(Clone)]
pub struct MediaMcpServer {
    client: Arc<MediaServiceClient>,
    knowledge: Arc<MusicKnowledgeService>,
}

impl MediaMcpServer {
    pub fn new(client: Arc<MediaServiceClient>) -> Self {
        let knowledge = MusicKnowledgeService::from_env()
            .or_else(|_| MusicKnowledgeService::new(MusicKnowledgeConfig::default()))
            .expect("MusicKnowledgeService HTTP client initialization must succeed");
        Self {
            client,
            knowledge: Arc::new(knowledge),
        }
    }

    pub fn with_knowledge(
        client: Arc<MediaServiceClient>,
        knowledge: Arc<MusicKnowledgeService>,
    ) -> Self {
        Self { client, knowledge }
    }

    pub async fn handle_rpc(&self, msg: Value) -> Option<Value> {
        let req_id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        if method == "notifications/initialized" {
            return None;
        }
        if method == "initialize" {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
                    "capabilities": { "tools": {} }
                }
            }));
        }
        if method == "tools/list" {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "tools": tools_spec() }
            }));
        }
        if method == "tools/call" {
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            return Some(match self.call_tool(tool_name, &args).await {
                Ok(res) => {
                    let is_err = !res.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "content": [{ "type": "text", "text": serde_json::to_string(&res).unwrap_or_default() }],
                            "isError": is_err
                        }
                    })
                }
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "content": [{ "type": "text", "text": json!({ "ok": false, "error": err.to_string() }).to_string() }],
                        "isError": true
                    }
                }),
            });
        }

        let id = req_id?;
        Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }))
    }

    async fn call_tool(&self, name: &str, args: &Value) -> anyhow::Result<Value> {
        match name {
            "media_search_and_play" => {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'query'"))?;
                let media_type = args
                    .get("media_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("track");
                let source = args
                    .get("source")
                    .and_then(|v| v.as_str())
                    .unwrap_or("any");
                let queue_mode = args
                    .get("queue_mode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("play");
                self.client
                    .search_and_play_with_queue_mode(query, media_type, source, queue_mode)
                    .await
            }
            "media_play_url" => {
                let url = args
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'url'"))?;
                let title = args.get("title").and_then(|v| v.as_str());
                self.client.play_url(url, title).await
            }
            "media_play_browser_audio" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'action'"))?;
                let url = args.get("url").and_then(|v| v.as_str());
                let label = args.get("label").and_then(|v| v.as_str());
                self.client.play_browser_audio(action, url, label).await
            }
            "browser_credentials_find" => {
                let url = args
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'url'"))?;
                self.client.browser_credentials_find(url).await
            }
            "browser_credentials_fill" => {
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'id'"))?;
                let field = args
                    .get("field")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'field'"))?;
                self.client.browser_credentials_fill(id, field).await
            }
            "messengers_list" => self.client.messengers_list().await,
            "media_control" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'action'"))?;
                let value = args.get("value");
                self.client.control(action, value).await
            }
            "media_now_playing" => {
                let mut val = serde_json::to_value(self.client.now_playing().await)?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("ok".to_string(), Value::Bool(true));
                }
                Ok(val)
            }
            "music_artist_profile" => {
                let artist = args
                    .get("artist")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'artist'"))?;
                let include_similar = args
                    .get("include_similar")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let include_top_tracks = args
                    .get("include_top_tracks")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(8);
                let res = self
                    .knowledge
                    .artist_profile(artist, include_similar, include_top_tracks, limit)
                    .await?;
                Ok(serde_json::to_value(res)?)
            }
            "music_find_similar" => {
                let mut artist = args
                    .get("artist")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let mut track = args
                    .get("track")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let use_now_playing = args
                    .get("use_now_playing")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let mut from_now_playing = false;

                if (artist.is_none() && track.is_none()) || use_now_playing {
                    let np = self.client.now_playing().await;
                    if artist.is_none() && !np.artist.trim().is_empty() {
                        artist = Some(np.artist.trim().to_string());
                        from_now_playing = true;
                    }
                    if track.is_none() && !np.title.trim().is_empty() {
                        track = Some(np.title.trim().to_string());
                        from_now_playing = true;
                    }
                }

                if artist.is_none() && track.is_none() {
                    return Ok(json!({
                        "ok": false,
                        "error": "Provide 'artist', 'track', or have a track currently playing with use_now_playing=true."
                    }));
                }

                let target = SimilarTarget::parse(args.get("target").and_then(|v| v.as_str()));
                let diversity =
                    SimilarityDiversity::parse(args.get("diversity").and_then(|v| v.as_str()));
                let exclude_artists = args
                    .get("exclude_artists")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(10);

                let res = self
                    .knowledge
                    .find_similar(
                        artist.as_deref(),
                        track.as_deref(),
                        from_now_playing,
                        target,
                        diversity,
                        &exclude_artists,
                        limit,
                    )
                    .await?;
                Ok(serde_json::to_value(res)?)
            }
            "music_explore_style" => {
                let style = args
                    .get("style")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'style'"))?;
                let mood = args.get("mood").and_then(|v| v.as_str());
                let language_or_region = args.get("language_or_region").and_then(|v| v.as_str());
                let exclude_artists = args
                    .get("exclude_artists")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(8);

                let res = self
                    .knowledge
                    .explore_style(style, mood, language_or_region, &exclude_artists, limit)
                    .await?;
                Ok(serde_json::to_value(res)?)
            }
            "cast_discover_devices" => {
                let subnet_cidr = args.get("subnet_cidr").and_then(|v| v.as_str());
                self.client.cast_discover_devices(subnet_cidr).await
            }
            "cast_list_devices" => self.client.cast_list_devices().await,
            "cast_bind_device" => {
                let host = args
                    .get("host")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'host'"))?;
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'name'"))?;
                let aliases = args
                    .get("aliases")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let is_default = args.get("is_default").and_then(|v| v.as_bool());
                let port = args
                    .get("port")
                    .and_then(|v| v.as_u64())
                    .and_then(|p| u16::try_from(p).ok());
                self.client
                    .cast_bind_device(host, name, aliases, is_default, port)
                    .await
            }
            "cast_unbind_device" => {
                let device = args
                    .get("device")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'device'"))?;
                self.client.cast_unbind_device(device).await
            }
            "cast_browser_start" => {
                let device = args.get("device").and_then(|v| v.as_str());
                let resolution = args.get("resolution").and_then(|v| v.as_str());
                let fps = args
                    .get("fps")
                    .and_then(|v| v.as_u64())
                    .and_then(|f| u16::try_from(f).ok());
                let latency_preset = args.get("latency_preset").and_then(|v| v.as_str());
                let transport = args.get("transport").and_then(|v| v.as_str());
                let audio_output = args.get("audio_output").and_then(|v| v.as_str());
                self.client
                    .cast_browser_start(
                        device,
                        resolution,
                        fps,
                        latency_preset,
                        transport,
                        audio_output,
                    )
                    .await
            }
            "cast_browser_stop" => self.client.cast_browser_stop().await,
            "cast_update_stream_settings" => {
                let resolution = args.get("resolution").and_then(|v| v.as_str());
                let fps = args
                    .get("fps")
                    .and_then(|v| v.as_u64())
                    .and_then(|f| u16::try_from(f).ok());
                let latency_preset = args.get("latency_preset").and_then(|v| v.as_str());
                let transport = args.get("transport").and_then(|v| v.as_str());
                let audio_output = args.get("audio_output").and_then(|v| v.as_str());
                let silent_audio_fallback =
                    args.get("silent_audio_fallback").and_then(|v| v.as_bool());
                self.client
                    .cast_update_stream_settings(
                        resolution,
                        fps,
                        latency_preset,
                        transport,
                        audio_output,
                        silent_audio_fallback,
                    )
                    .await
            }
            "station_led_get" => {
                let include_source = args
                    .get("include_source")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.client.station_led_get(include_source).await
            }
            "station_led_set" => self.client.station_led_set(args).await,
            "station_led_effect" => {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'action'"))?;
                let id = args
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow::anyhow!("Missing required argument 'id'"))?;
                let source = args.get("source").and_then(Value::as_str);
                self.client.station_led_effect(action, id, source).await
            }
            other => Err(anyhow::anyhow!("Unknown tool: {other}")),
        }
    }

    pub async fn run_stdio(&self) -> anyhow::Result<()> {
        let mut reader = BufReader::new(tokio::io::stdin());
        let mut stdout = tokio::io::stdout();
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).await?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(resp) = self.handle_rpc(msg).await {
                let mut out = serde_json::to_string(&resp)?;
                out.push('\n');
                stdout.write_all(out.as_bytes()).await?;
                stdout.flush().await?;
            }
        }
        Ok(())
    }

    pub fn build_http_router(&self) -> Router {
        Router::new()
            .route("/healthz", get(handle_healthz))
            .route("/mcp", post(handle_mcp))
            .with_state(self.clone())
    }
}

async fn handle_healthz() -> Response {
    Json(json!({ "status": "ok", "server": SERVER_NAME })).into_response()
}

async fn handle_mcp(State(srv): State<MediaMcpServer>, Json(payload): Json<Value>) -> Response {
    match srv.handle_rpc(payload).await {
        Some(resp) => Json(resp).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}
