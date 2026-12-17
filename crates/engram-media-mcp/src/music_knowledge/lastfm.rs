use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::Client;
use serde_json::Value;

use crate::music_knowledge::cache::MusicCache;
use crate::music_knowledge::listenbrainz::round3;
use crate::music_knowledge::types::{
    format_play_query, norm_key, SimilarArtistItem, TrackCandidate,
};

pub const DEFAULT_LASTFM_API_URL: &str = "https://ws.audioscrobbler.com/2.0/";
const LASTFM_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

/// Optional Last.fm API enricher (active only when `LASTFM_API_KEY` is provided).
/// Complements MusicBrainz + ListenBrainz with strong Russian/indie similarity coverage.
pub struct LastFmClient {
    base_url: String,
    api_key: String,
    user_agent: String,
    client: Client,
    cache: Arc<MusicCache>,
}

impl LastFmClient {
    pub fn new(
        base_url: String,
        api_key: String,
        user_agent: String,
        client: Client,
        cache: Arc<MusicCache>,
    ) -> Option<Self> {
        let key = api_key.trim().to_string();
        if key.is_empty() {
            return None;
        }
        let clean_url = base_url.trim().to_string();
        Some(Self {
            base_url: if clean_url.is_empty() {
                DEFAULT_LASTFM_API_URL.to_string()
            } else {
                clean_url
            },
            api_key: key,
            user_agent,
            client,
            cache,
        })
    }

    async fn call_method(
        &self,
        cache_key: &str,
        method: &str,
        extra_params: &[(&str, String)],
    ) -> Result<Value> {
        if let Some(hit) = self.cache.get(cache_key) {
            return Ok(hit);
        }

        let mut params: Vec<(&str, String)> = Vec::with_capacity(extra_params.len() + 3);
        params.push(("method", method.to_string()));
        params.push(("api_key", self.api_key.clone()));
        params.push(("format", "json".to_string()));
        for (k, v) in extra_params {
            params.push((*k, v.clone()));
        }

        let resp = self
            .client
            .get(&self.base_url)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .query(&params)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(anyhow!("Last.fm HTTP {status} for {method}"));
        }
        let data: Value = resp.json().await?;
        if let Some(err_code) = data.get("error") {
            let msg = data
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            return Err(anyhow!("Last.fm error {err_code}: {msg}"));
        }
        self.cache.set(cache_key, data.clone(), LASTFM_CACHE_TTL);
        Ok(data)
    }

    pub async fn similar_artists(
        &self,
        artist: &str,
        limit: usize,
    ) -> Result<Vec<SimilarArtistItem>> {
        let lim = limit.clamp(1, 30);
        let cache_key = format!("lfm:sim_artist:{}:{lim}", norm_key(artist));
        let data = self
            .call_method(
                &cache_key,
                "artist.getSimilar",
                &[
                    ("artist", artist.to_string()),
                    ("autocorrect", "1".to_string()),
                    ("limit", lim.to_string()),
                ],
            )
            .await?;

        let mut out = Vec::new();
        if let Some(arr) = data
            .get("similarartists")
            .and_then(|s| s.get("artist"))
            .and_then(|a| a.as_array())
        {
            for item in arr {
                let name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let mbid = item
                    .get("mbid")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let score = item
                    .get("match")
                    .and_then(|v| {
                        v.as_f64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                    })
                    .unwrap_or(0.5)
                    .clamp(0.05, 1.0);
                out.push(SimilarArtistItem {
                    name: name.to_string(),
                    mbid,
                    disambiguation: None,
                    score: round3(score),
                    sources: vec!["lastfm".to_string()],
                });
            }
        }
        Ok(out)
    }

    pub async fn artist_top_tracks(
        &self,
        artist: &str,
        limit: usize,
    ) -> Result<Vec<TrackCandidate>> {
        let lim = limit.clamp(1, 20);
        let cache_key = format!("lfm:top_tracks:{}:{lim}", norm_key(artist));
        let data = self
            .call_method(
                &cache_key,
                "artist.getTopTracks",
                &[
                    ("artist", artist.to_string()),
                    ("autocorrect", "1".to_string()),
                    ("limit", lim.to_string()),
                ],
            )
            .await?;

        let mut out = Vec::new();
        if let Some(arr) = data
            .get("toptracks")
            .and_then(|s| s.get("track"))
            .and_then(|a| a.as_array())
        {
            let total = arr.len().max(1) as f64;
            for (idx, item) in arr.iter().enumerate() {
                let title = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if title.is_empty() {
                    continue;
                }
                let a_name = item
                    .get("artist")
                    .and_then(|a| a.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(artist);
                let mbid = item
                    .get("mbid")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let score = (1.0 - (idx as f64 / (total + 1.0)) * 0.45).clamp(0.25, 1.0);
                out.push(TrackCandidate {
                    play_query: format_play_query(a_name, title),
                    artist: a_name.to_string(),
                    title: title.to_string(),
                    release: None,
                    recording_mbid: mbid,
                    score: round3(score),
                    sources: vec!["lastfm".to_string()],
                });
            }
        }
        Ok(out)
    }

    pub async fn similar_tracks(
        &self,
        artist: &str,
        track: &str,
        limit: usize,
    ) -> Result<Vec<TrackCandidate>> {
        let lim = limit.clamp(1, 30);
        let cache_key = format!(
            "lfm:sim_track:{}:{}:{lim}",
            norm_key(artist),
            norm_key(track)
        );
        let data = self
            .call_method(
                &cache_key,
                "track.getSimilar",
                &[
                    ("artist", artist.to_string()),
                    ("track", track.to_string()),
                    ("autocorrect", "1".to_string()),
                    ("limit", lim.to_string()),
                ],
            )
            .await?;

        let mut out = Vec::new();
        if let Some(arr) = data
            .get("similartracks")
            .and_then(|s| s.get("track"))
            .and_then(|a| a.as_array())
        {
            for item in arr {
                let title = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let a_name = item
                    .get("artist")
                    .and_then(|a| a.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if title.is_empty() || a_name.is_empty() {
                    continue;
                }
                let score = item
                    .get("match")
                    .and_then(|v| {
                        v.as_f64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                    })
                    .unwrap_or(0.5)
                    .clamp(0.05, 1.0);
                let mbid = item
                    .get("mbid")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                out.push(TrackCandidate {
                    play_query: format_play_query(a_name, title),
                    artist: a_name.to_string(),
                    title: title.to_string(),
                    release: None,
                    recording_mbid: mbid,
                    score: round3(score),
                    sources: vec!["lastfm".to_string()],
                });
            }
        }
        Ok(out)
    }

    pub async fn tag_top_tracks(&self, tag: &str, limit: usize) -> Result<Vec<TrackCandidate>> {
        let lim = limit.clamp(1, 25);
        let cache_key = format!("lfm:tag_tracks:{}:{lim}", norm_key(tag));
        let data = self
            .call_method(
                &cache_key,
                "tag.getTopTracks",
                &[("tag", tag.to_string()), ("limit", lim.to_string())],
            )
            .await?;

        let mut out = Vec::new();
        if let Some(arr) = data
            .get("tracks")
            .and_then(|s| s.get("track"))
            .and_then(|a| a.as_array())
        {
            let total = arr.len().max(1) as f64;
            for (idx, item) in arr.iter().enumerate() {
                let title = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let a_name = item
                    .get("artist")
                    .and_then(|a| a.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if title.is_empty() || a_name.is_empty() {
                    continue;
                }
                let score = (1.0 - (idx as f64 / (total + 1.0)) * 0.45).clamp(0.25, 1.0);
                out.push(TrackCandidate {
                    play_query: format_play_query(a_name, title),
                    artist: a_name.to_string(),
                    title: title.to_string(),
                    release: None,
                    recording_mbid: None,
                    score: round3(score),
                    sources: vec!["lastfm".to_string()],
                });
            }
        }
        Ok(out)
    }
}
