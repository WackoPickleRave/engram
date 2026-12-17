use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use reqwest::Client;
use serde_json::Value;
use tracing::debug;

use crate::music_knowledge::cache::MusicCache;
use crate::music_knowledge::types::{
    format_play_query, norm_key, SimilarArtistItem, TrackCandidate,
};

pub const DEFAULT_LISTENBRAINZ_API_URL: &str = "https://api.listenbrainz.org/1";
pub const DEFAULT_LISTENBRAINZ_LABS_URL: &str = "https://labs.api.listenbrainz.org";

/// Canonical precomputed collaborative-filtering algorithms on ListenBrainz Labs.
pub const LB_SIMILAR_ARTISTS_ALGO: &str =
    "session_based_days_9000_session_300_contribution_5_threshold_15_limit_50_skip_30";
pub const LB_SIMILAR_RECORDINGS_ALGO: &str =
    "session_based_days_9000_session_300_contribution_5_threshold_15_limit_50_skip_30";
pub const LB_MLHD_SIMILAR_RECORDINGS_ALGO: &str =
    "session_based_mlhd_session_300_contribution_5_threshold_15_limit_50_skip_30";

const LABS_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);
const RADIO_CACHE_TTL: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug, Clone)]
pub struct RecordingSearchHit {
    pub recording_mbid: String,
    pub recording_name: String,
    pub artist_credit_name: String,
    pub release_name: Option<String>,
}

pub struct ListenBrainzClient {
    api_url: String,
    labs_url: String,
    token: Option<String>,
    user_agent: String,
    client: Client,
    cache: Arc<MusicCache>,
}

impl ListenBrainzClient {
    pub fn new(
        api_url: String,
        labs_url: String,
        token: Option<String>,
        user_agent: String,
        client: Client,
        cache: Arc<MusicCache>,
    ) -> Self {
        let clean_api = api_url.trim().trim_end_matches('/').to_string();
        let clean_labs = labs_url.trim().trim_end_matches('/').to_string();
        let clean_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        Self {
            api_url: if clean_api.is_empty() {
                DEFAULT_LISTENBRAINZ_API_URL.to_string()
            } else {
                clean_api
            },
            labs_url: if clean_labs.is_empty() {
                DEFAULT_LISTENBRAINZ_LABS_URL.to_string()
            } else {
                clean_labs
            },
            token: clean_token,
            user_agent,
            client,
            cache,
        }
    }

    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    async fn get_json_cached(
        &self,
        cache_key: &str,
        url: &str,
        query: &[(&str, String)],
        with_auth: bool,
        ttl: Duration,
    ) -> Result<Value> {
        if let Some(hit) = self.cache.get(cache_key) {
            return Ok(hit);
        }

        let mut req = self
            .client
            .get(url)
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .header(reqwest::header::ACCEPT, "application/json")
            .query(query);

        if with_auth {
            if let Some(tok) = &self.token {
                req = req.header(reqwest::header::AUTHORIZATION, format!("Token {tok}"));
            }
        }

        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(anyhow!(
                "ListenBrainz HTTP {status} for {url}: {}",
                body.chars().take(160).collect::<String>()
            ));
        }

        let data: Value = resp.json().await?;
        self.cache.set(cache_key, data.clone(), ttl);
        Ok(data)
    }

    /// Zero-auth collaborative-filtering similar artists from ListenBrainz Labs.
    pub async fn similar_artists(
        &self,
        artist_mbid: &str,
        limit: usize,
    ) -> Result<Vec<SimilarArtistItem>> {
        let clean = artist_mbid.trim();
        let cache_key = format!("lb:similar_artists:{clean}");
        let url = format!("{}/similar-artists/json", self.labs_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[
                    ("artist_mbids", clean.to_string()),
                    ("algorithm", LB_SIMILAR_ARTISTS_ALGO.to_string()),
                ],
                false,
                LABS_CACHE_TTL,
            )
            .await?;

        let mut raw: Vec<(f64, SimilarArtistItem)> = Vec::new();
        if let Some(arr) = data.as_array() {
            let max_score = arr
                .iter()
                .filter_map(|x| x.get("score").and_then(|s| s.as_f64()))
                .fold(0.0_f64, f64::max)
                .max(1.0);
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
                    .get("artist_mbid")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let disambiguation = item
                    .get("comment")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let raw_score = item.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let norm_score = (raw_score / max_score).clamp(0.05, 1.0);
                raw.push((
                    norm_score,
                    SimilarArtistItem {
                        name: name.to_string(),
                        mbid,
                        disambiguation,
                        score: round3(norm_score),
                        sources: vec!["listenbrainz".to_string()],
                    },
                ));
            }
        }
        raw.sort_by(|a, b| b.0.total_cmp(&a.0));
        Ok(raw
            .into_iter()
            .take(limit.clamp(1, 50))
            .map(|(_, x)| x)
            .collect())
    }

    /// Zero-auth collaborative-filtering similar recordings from ListenBrainz Labs
    /// (live listening sessions + optional MLHD+ historical graph).
    pub async fn similar_recordings(
        &self,
        recording_mbid: &str,
        include_mlhd: bool,
        limit: usize,
    ) -> Result<Vec<TrackCandidate>> {
        let clean = recording_mbid.trim();
        let primary_url = format!("{}/similar-recordings/json", self.labs_url);
        let primary_key = format!("lb:similar_recs:{clean}");
        let primary_res = self
            .get_json_cached(
                &primary_key,
                &primary_url,
                &[
                    ("recording_mbids", clean.to_string()),
                    ("algorithm", LB_SIMILAR_RECORDINGS_ALGO.to_string()),
                ],
                false,
                LABS_CACHE_TTL,
            )
            .await;

        let mut tracks = match primary_res {
            Ok(data) => parse_labs_recordings(&data, "listenbrainz"),
            Err(err) => {
                debug!("ListenBrainz similar-recordings failed for {clean}: {err}");
                Vec::new()
            }
        };

        if include_mlhd || tracks.len() < limit {
            let mlhd_url = format!("{}/mlhd-similar-recordings/json", self.labs_url);
            let mlhd_key = format!("lb:mlhd_similar_recs:{clean}");
            match self
                .get_json_cached(
                    &mlhd_key,
                    &mlhd_url,
                    &[
                        ("recording_mbids", clean.to_string()),
                        ("algorithm", LB_MLHD_SIMILAR_RECORDINGS_ALGO.to_string()),
                    ],
                    false,
                    LABS_CACHE_TTL,
                )
                .await
            {
                Ok(data) => {
                    let extra = parse_labs_recordings(&data, "listenbrainz_mlhd");
                    tracks.extend(extra);
                }
                Err(err) => {
                    debug!("ListenBrainz mlhd-similar-recordings failed for {clean}: {err}");
                }
            }
        }

        Ok(tracks)
    }

    /// Zero-auth fast canonical recording search on ListenBrainz Labs.
    pub async fn search_recordings(&self, query: &str) -> Result<Vec<RecordingSearchHit>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let cache_key = format!("lb:rec_search:{}", norm_key(q));
        let url = format!("{}/recording-search/json", self.labs_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[("query", q.to_string())],
                false,
                LABS_CACHE_TTL,
            )
            .await?;

        let mut hits = Vec::new();
        if let Some(arr) = data.as_array() {
            for item in arr {
                let recording_mbid = item
                    .get("recording_mbid")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let recording_name = item
                    .get("recording_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let artist_credit_name = item
                    .get("artist_credit_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if recording_mbid.is_empty()
                    || recording_name.is_empty()
                    || artist_credit_name.is_empty()
                {
                    continue;
                }
                let release_name = item
                    .get("release_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                hits.push(RecordingSearchHit {
                    recording_mbid: recording_mbid.to_string(),
                    recording_name: recording_name.to_string(),
                    artist_credit_name: artist_credit_name.to_string(),
                    release_name,
                });
            }
        }
        Ok(hits)
    }

    /// Zero-auth related tags/subgenres from ListenBrainz Labs.
    pub async fn similar_tags(&self, tag: &str, limit: usize) -> Result<Vec<String>> {
        let clean = tag.trim().to_lowercase();
        if clean.is_empty() {
            return Ok(Vec::new());
        }
        let cache_key = format!("lb:tag_sim:{clean}");
        let url = format!("{}/tag-similarity/json", self.labs_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[("tag", clean.clone())],
                false,
                LABS_CACHE_TTL,
            )
            .await?;

        let mut out = Vec::new();
        if let Some(arr) = data.as_array() {
            for item in arr {
                let count = item.get("count").and_then(|v| v.as_i64()).unwrap_or(0);
                if count < 5 {
                    continue;
                }
                let Some(sim) = item
                    .get("similar_tag")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .map(str::to_lowercase)
                else {
                    continue;
                };
                if sim.is_empty() || sim == clean || is_noisy_tag(&sim) {
                    continue;
                }
                out.push(sim);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Zero-auth recording metadata (tags + artist + release) from ListenBrainz Core API.
    pub async fn recording_tags(&self, recording_mbid: &str) -> Result<Vec<String>> {
        let clean = recording_mbid.trim();
        let cache_key = format!("lb:rec_meta:{clean}");
        let url = format!("{}/metadata/recording/", self.api_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[
                    ("recording_mbids", clean.to_string()),
                    ("inc", "artist+tag".to_string()),
                ],
                false,
                LABS_CACHE_TTL,
            )
            .await?;

        let mut tags = Vec::new();
        if let Some(rec_obj) = data.get(clean) {
            for section in ["recording", "artist"] {
                if let Some(arr) = rec_obj
                    .get("tag")
                    .and_then(|t| t.get(section))
                    .and_then(|a| a.as_array())
                {
                    for t in arr {
                        if let Some(name) = t
                            .get("tag")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .map(str::to_lowercase)
                        {
                            if !name.is_empty() && !tags.contains(&name) {
                                tags.push(name);
                            }
                        }
                    }
                }
            }
        }
        Ok(tags.into_iter().take(10).collect())
    }

    /// Optional token-authenticated ListenBrainz top recordings for an artist.
    pub async fn top_recordings_for_artist(
        &self,
        artist_mbid: &str,
        limit: usize,
    ) -> Result<Vec<TrackCandidate>> {
        if !self.has_token() {
            return Ok(Vec::new());
        }
        let clean = artist_mbid.trim();
        let cache_key = format!("lb:top_recs:{clean}");
        let url = format!(
            "{}/popularity/top-recordings-for-artist/{clean}",
            self.api_url
        );
        let data = self
            .get_json_cached(&cache_key, &url, &[], true, LABS_CACHE_TTL)
            .await?;

        let mut tracks = Vec::new();
        if let Some(arr) = data.as_array() {
            let max_listens = arr
                .iter()
                .filter_map(|x| x.get("total_listen_count").or_else(|| x.get("listen_count")))
                .filter_map(|v| v.as_f64())
                .fold(0.0_f64, f64::max)
                .max(1.0);
            for item in arr.iter().take(limit.clamp(1, 25)) {
                let title = item
                    .get("recording_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let artist = item
                    .get("artist_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if title.is_empty() || artist.is_empty() {
                    continue;
                }
                let listens = item
                    .get("total_listen_count")
                    .or_else(|| item.get("listen_count"))
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1.0);
                let rec_mbid = item
                    .get("recording_mbid")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let release = item
                    .get("release_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                tracks.push(TrackCandidate {
                    play_query: format_play_query(artist, title),
                    artist: artist.to_string(),
                    title: title.to_string(),
                    release,
                    recording_mbid: rec_mbid,
                    score: round3((listens / max_listens).clamp(0.1, 1.0)),
                    sources: vec!["listenbrainz_popularity".to_string()],
                });
            }
        }
        Ok(tracks)
    }

    /// Optional token-authenticated ListenBrainz LB Radio (Troi) playlist generation.
    pub async fn lb_radio(
        &self,
        prompt: &str,
        mode: &str,
        limit: usize,
    ) -> Result<Vec<TrackCandidate>> {
        if !self.has_token() {
            return Ok(Vec::new());
        }
        let cache_key = format!("lb:radio:{mode}:{}", norm_key(prompt));
        let url = format!("{}/explore/lb-radio", self.api_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[
                    ("prompt", prompt.to_string()),
                    ("mode", mode.to_string()),
                ],
                true,
                RADIO_CACHE_TTL,
            )
            .await?;

        let mut tracks = Vec::new();
        let track_arr = data
            .get("payload")
            .and_then(|p| p.get("jspf"))
            .and_then(|j| j.get("playlist"))
            .and_then(|pl| pl.get("track"))
            .and_then(|t| t.as_array());

        if let Some(arr) = track_arr {
            let total = arr.len().max(1) as f64;
            for (idx, item) in arr.iter().take(limit.clamp(1, 30)).enumerate() {
                let title = item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                let artist = item
                    .get("creator")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if title.is_empty() || artist.is_empty() {
                    continue;
                }
                let release = item
                    .get("album")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let rec_mbid = item
                    .get("identifier")
                    .and_then(|v| v.as_array())
                    .and_then(|ids| ids.first())
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.rsplit('/').next())
                    .map(ToString::to_string);
                let rank_score = (1.0 - (idx as f64 / (total + 1.0)) * 0.4).clamp(0.3, 1.0);
                tracks.push(TrackCandidate {
                    play_query: format_play_query(artist, title),
                    artist: artist.to_string(),
                    title: title.to_string(),
                    release,
                    recording_mbid: rec_mbid,
                    score: round3(rank_score),
                    sources: vec!["listenbrainz_radio".to_string()],
                });
            }
        }
        Ok(tracks)
    }
}

fn parse_labs_recordings(data: &Value, source_name: &str) -> Vec<TrackCandidate> {
    let Some(arr) = data.as_array() else {
        return Vec::new();
    };
    let max_score = arr
        .iter()
        .filter_map(|x| x.get("score").and_then(|s| s.as_f64()))
        .fold(0.0_f64, f64::max)
        .max(1.0);

    let mut out = Vec::new();
    for item in arr {
        let title = item
            .get("recording_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let artist = item
            .get("artist_credit_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if title.is_empty() || artist.is_empty() {
            continue;
        }
        let rec_mbid = item
            .get("recording_mbid")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let release = item
            .get("release_name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let raw_score = item.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let norm_score = (raw_score / max_score).clamp(0.05, 1.0);
        out.push(TrackCandidate {
            play_query: format_play_query(artist, title),
            artist: artist.to_string(),
            title: title.to_string(),
            release,
            recording_mbid: rec_mbid,
            score: round3(norm_score),
            sources: vec![source_name.to_string()],
        });
    }
    out
}

fn is_noisy_tag(tag: &str) -> bool {
    let t = tag.trim();
    if t.len() < 3 || t.len() > 36 {
        return true;
    }
    // Skip pure years/decades or numeric prefix junk like "17 rock", "00s", "90s"
    if t.chars().all(|c| c.is_ascii_digit() || c == 's' || c == '\'') {
        return true;
    }
    if t.starts_with(|c: char| c.is_ascii_digit()) {
        return true;
    }
    matches!(
        t,
        "favorites"
            | "favourite"
            | "favorite"
            | "seen live"
            | "awesome"
            | "albums i own"
            | "under 2000 listeners"
            | "spotify"
            | "my music"
            | "good"
            | "love"
            | "best"
    )
}

pub fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
