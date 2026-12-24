use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tracing::debug;

use crate::music_knowledge::cache::MusicCache;
use crate::music_knowledge::types::{
    format_play_query, norm_key, ArtistRelations, ArtistSummary, ReleaseItem, TrackCandidate,
};

pub const DEFAULT_MUSICBRAINZ_URL: &str = "https://musicbrainz.org/ws/2";
const ARTIST_CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const SEARCH_CACHE_TTL: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone)]
pub struct ArtistLookup {
    pub summary: ArtistSummary,
    pub relations: ArtistRelations,
    pub key_releases: Vec<ReleaseItem>,
}

pub struct MusicBrainzClient {
    base_url: String,
    user_agent: String,
    client: Client,
    cache: Arc<MusicCache>,
    min_interval: Duration,
    last_request: AsyncMutex<Option<Instant>>,
}

impl MusicBrainzClient {
    pub fn new(
        base_url: String,
        user_agent: String,
        client: Client,
        cache: Arc<MusicCache>,
    ) -> Self {
        let trimmed = base_url.trim().trim_end_matches('/').to_string();
        let is_public_mb = trimmed.contains("musicbrainz.org");
        Self {
            base_url: if trimmed.is_empty() {
                DEFAULT_MUSICBRAINZ_URL.to_string()
            } else {
                trimmed
            },
            user_agent,
            client,
            cache,
            min_interval: if is_public_mb {
                Duration::from_millis(1100)
            } else {
                Duration::ZERO
            },
            last_request: AsyncMutex::new(None),
        }
    }

    async fn pace_request(&self) {
        if self.min_interval.is_zero() {
            return;
        }
        let mut last = self.last_request.lock().await;
        if let Some(prev) = *last {
            let elapsed = prev.elapsed();
            if elapsed < self.min_interval {
                tokio::time::sleep(self.min_interval - elapsed).await;
            }
        }
        *last = Some(Instant::now());
    }

    async fn get_json_cached(
        &self,
        cache_key: &str,
        url: &str,
        query: &[(&str, String)],
        ttl: Duration,
    ) -> Result<Value> {
        if let Some(hit) = self.cache.get(cache_key) {
            return Ok(hit);
        }

        let mut last_err = None;
        for attempt in 0..3u32 {
            self.pace_request().await;
            let resp = self
                .client
                .get(url)
                .header(reqwest::header::USER_AGENT, &self.user_agent)
                .header(reqwest::header::ACCEPT, "application/json")
                .query(query)
                .send()
                .await;

            match resp {
                Ok(r) => {
                    let status = r.status();
                    if status.is_success() {
                        let data: Value = r.json().await?;
                        self.cache.set(cache_key, data.clone(), ttl);
                        return Ok(data);
                    }
                    if matches!(
                        status,
                        StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
                    ) && attempt < 2
                    {
                        let backoff_ms = 500 * u64::from(attempt + 1);
                        debug!(
                            "MusicBrainz busy ({status}) on attempt {}, retrying in {backoff_ms}ms",
                            attempt + 1
                        );
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                        continue;
                    }
                    let body = r.text().await.unwrap_or_default();
                    return Err(anyhow!(
                        "MusicBrainz HTTP {status}: {}",
                        body.chars().take(160).collect::<String>()
                    ));
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    }
                }
            }
        }

        Err(anyhow!(
            "MusicBrainz request failed: {}",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unknown error".to_string())
        ))
    }

    pub async fn search_artists(&self, artist_name: &str, limit: usize) -> Result<Vec<ArtistSummary>> {
        let phrase = escape_lucene_phrase(artist_name);
        let bare = escape_lucene(artist_name);
        let lucene = format!("artist:\"{phrase}\" OR alias:\"{phrase}\" OR {bare}");
        let lim = limit.clamp(1, 25);
        let cache_key = format!("mb:artist_search:{}:{lim}", norm_key(artist_name));
        let url = format!("{}/artist/", self.base_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[
                    ("query", lucene),
                    ("limit", lim.to_string()),
                    ("fmt", "json".to_string()),
                ],
                SEARCH_CACHE_TTL,
            )
            .await?;

        let mut out = Vec::new();
        if let Some(arr) = data.get("artists").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(summary) = parse_artist_summary(item) {
                    out.push(summary);
                }
            }
        }
        Ok(out)
    }

    pub async fn search_artists_by_tags(
        &self,
        tags: &[String],
        region_clause: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtistSummary>> {
        if tags.is_empty() {
            return Ok(Vec::new());
        }
        let lim = limit.clamp(1, 25);
        let tag_expr = if tags.len() == 1 {
            format!("tag:\"{}\"", escape_lucene_phrase(&tags[0]))
        } else {
            let parts: Vec<String> = tags
                .iter()
                .take(3)
                .map(|t| format!("tag:\"{}\"", escape_lucene_phrase(t)))
                .collect();
            format!("({})", parts.join(" OR "))
        };
        let lucene = match region_clause.filter(|s| !s.trim().is_empty()) {
            Some(rc) => format!("{tag_expr} AND ({rc})"),
            None => tag_expr,
        };
        let cache_key = format!("mb:artist_tags:{lucene}:{lim}");
        let url = format!("{}/artist/", self.base_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[
                    ("query", lucene),
                    ("limit", lim.to_string()),
                    ("fmt", "json".to_string()),
                ],
                SEARCH_CACHE_TTL,
            )
            .await?;

        let mut scored: Vec<(i64, ArtistSummary)> = Vec::new();
        if let Some(arr) = data.get("artists").and_then(|v| v.as_array()) {
            for item in arr {
                let mb_score = item.get("score").and_then(|v| v.as_i64()).unwrap_or(0);
                let tag_votes: i64 = item
                    .get("tags")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|t| t.get("count").and_then(|c| c.as_i64()))
                            .filter(|&c| c > 0)
                            .sum()
                    })
                    .unwrap_or(0);
                if let Some(summary) = parse_artist_summary(item) {
                    // Combine Lucene relevance with community tag vote weight to prefer notable artists.
                    let rank = mb_score * 10 + tag_votes.min(500);
                    scored.push((rank, summary));
                }
            }
        }
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        Ok(scored.into_iter().map(|(_, s)| s).collect())
    }

    pub async fn lookup_artist(&self, mbid: &str) -> Result<ArtistLookup> {
        let clean = mbid.trim();
        let cache_key = format!("mb:artist_lookup:{clean}");
        let url = format!("{}/artist/{clean}", self.base_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[
                    (
                        "inc",
                        "tags+artist-rels+release-groups+aliases".to_string(),
                    ),
                    ("fmt", "json".to_string()),
                ],
                ARTIST_CACHE_TTL,
            )
            .await?;

        let summary = parse_artist_summary(&data)
            .ok_or_else(|| anyhow!("MusicBrainz artist lookup missing required fields"))?;
        let relations = parse_artist_relations(&data, &summary.name);
        let key_releases = parse_release_groups(&data, 10);

        Ok(ArtistLookup {
            summary,
            relations,
            key_releases,
        })
    }

    pub async fn search_artist_album_recordings(
        &self,
        artist_mbid: &str,
        artist_name: &str,
        limit: usize,
    ) -> Result<Vec<TrackCandidate>> {
        let lim = limit.clamp(1, 25);
        let lucene = format!("arid:{artist_mbid} AND primarytype:Album");
        let cache_key = format!("mb:artist_recs:{artist_mbid}:{lim}");
        let url = format!("{}/recording/", self.base_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[
                    ("query", lucene),
                    ("limit", lim.to_string()),
                    ("fmt", "json".to_string()),
                ],
                SEARCH_CACHE_TTL,
            )
            .await?;

        let mut seen = HashSet::new();
        let mut out = Vec::new();
        if let Some(arr) = data.get("recordings").and_then(|v| v.as_array()) {
            for rec in arr {
                let title = rec
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if title.is_empty() || is_noisy_track_title(title) {
                    continue;
                }
                let key = norm_key(title);
                if !seen.insert(key) {
                    continue;
                }
                let rec_mbid = rec
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let release = rec
                    .get("releases")
                    .and_then(|v| v.as_array())
                    .and_then(|rels| rels.first())
                    .and_then(|r| r.get("title"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let score = rec
                    .get("score")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(50.0)
                    / 100.0;
                out.push(TrackCandidate {
                    artist: artist_name.to_string(),
                    title: title.to_string(),
                    release,
                    recording_mbid: rec_mbid,
                    score,
                    sources: vec!["musicbrainz".to_string()],
                    play_query: format_play_query(artist_name, title),
                });
            }
        }
        Ok(out)
    }

    pub async fn search_recording_by_artist_track(
        &self,
        artist: Option<&str>,
        track: &str,
        limit: usize,
    ) -> Result<Vec<TrackCandidate>> {
        let lim = limit.clamp(1, 15);
        let lucene = match artist.map(str::trim).filter(|s| !s.is_empty()) {
            Some(a) => format!(
                "recording:\"{}\" AND artist:\"{}\"",
                escape_lucene_phrase(track),
                escape_lucene_phrase(a)
            ),
            None => format!("recording:\"{}\"", escape_lucene_phrase(track)),
        };
        let cache_key = format!("mb:rec_search:{lucene}:{lim}");
        let url = format!("{}/recording/", self.base_url);
        let data = self
            .get_json_cached(
                &cache_key,
                &url,
                &[
                    ("query", lucene),
                    ("limit", lim.to_string()),
                    ("fmt", "json".to_string()),
                ],
                SEARCH_CACHE_TTL,
            )
            .await?;

        let mut out = Vec::new();
        if let Some(arr) = data.get("recordings").and_then(|v| v.as_array()) {
            for rec in arr {
                let title = rec
                    .get("title")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if title.is_empty() {
                    continue;
                }
                let artist_name = rec
                    .get("artist-credit")
                    .and_then(|v| v.as_array())
                    .and_then(|ac| ac.first())
                    .and_then(|c| {
                        c.get("name")
                            .or_else(|| c.get("artist").and_then(|a| a.get("name")))
                    })
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or(artist)
                    .unwrap_or("")
                    .to_string();
                let rec_mbid = rec
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let release = rec
                    .get("releases")
                    .and_then(|v| v.as_array())
                    .and_then(|rels| rels.first())
                    .and_then(|r| r.get("title"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let score = rec
                    .get("score")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(50.0)
                    / 100.0;
                out.push(TrackCandidate {
                    play_query: format_play_query(&artist_name, title),
                    artist: artist_name,
                    title: title.to_string(),
                    release,
                    recording_mbid: rec_mbid,
                    score,
                    sources: vec!["musicbrainz".to_string()],
                });
            }
        }
        Ok(out)
    }
}

/// Escape a string for use inside a Lucene double-quoted phrase (`"..."`).
pub fn escape_lucene_phrase(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.trim().chars() {
        if matches!(ch, '"' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn escape_lucene(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.trim().chars() {
        if matches!(
            ch,
            '+' | '-' | '&' | '|' | '!' | '(' | ')' | '{' | '}' | '[' | ']' | '^' | '"' | '~' | '*' | '?' | ':' | '\\' | '/'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn parse_artist_summary(v: &Value) -> Option<ArtistSummary> {
    let mbid = v.get("id").and_then(|x| x.as_str())?.trim().to_string();
    let name = v.get("name").and_then(|x| x.as_str())?.trim().to_string();
    if mbid.is_empty() || name.is_empty() {
        return None;
    }

    let disambiguation = v
        .get("disambiguation")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let artist_type = v
        .get("type")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let country = v
        .get("country")
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let area = v
        .get("area")
        .and_then(|a| a.get("name"))
        .and_then(|x| x.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let active_years = v.get("life-span").and_then(|ls| {
        let begin = ls
            .get("begin")
            .and_then(|x| x.as_str())
            .and_then(|s| s.get(..4));
        let end = ls
            .get("end")
            .and_then(|x| x.as_str())
            .and_then(|s| s.get(..4));
        let ended = ls.get("ended").and_then(|x| x.as_bool()).unwrap_or(false);
        match (begin, end, ended) {
            (Some(b), Some(e), _) => Some(format!("{b}–{e}")),
            (Some(b), None, false) => Some(format!("{b}–present")),
            (Some(b), None, true) => Some(format!("{b}–ended")),
            _ => None,
        }
    });

    let mut alias_seen = HashSet::new();
    alias_seen.insert(norm_key(&name));
    let mut aliases = Vec::new();
    if let Some(arr) = v.get("aliases").and_then(|x| x.as_array()) {
        for a in arr {
            if let Some(aname) = a.get("name").and_then(|x| x.as_str()).map(str::trim) {
                if !aname.is_empty() && alias_seen.insert(norm_key(aname)) {
                    aliases.push(aname.to_string());
                    if aliases.len() >= 6 {
                        break;
                    }
                }
            }
        }
    }

    let mut tag_pairs: Vec<(i64, String)> = v
        .get("tags")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let count = t.get("count").and_then(|c| c.as_i64()).unwrap_or(0);
                    let tname = t.get("name").and_then(|n| n.as_str())?.trim().to_lowercase();
                    if count > 0 && !tname.is_empty() {
                        Some((count, tname))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    tag_pairs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let tags = tag_pairs
        .into_iter()
        .map(|(_, t)| t)
        .take(10)
        .collect();

    Some(ArtistSummary {
        mbid,
        name,
        disambiguation,
        artist_type,
        country,
        area,
        active_years,
        aliases,
        tags,
    })
}

fn parse_artist_relations(v: &Value, self_name: &str) -> ArtistRelations {
    let mut rels = ArtistRelations::default();
    let self_key = norm_key(self_name);
    let mut seen_members = HashSet::new();
    let mut seen_member_of = HashSet::new();
    let mut seen_collab = HashSet::new();
    let mut seen_related = HashSet::new();

    let Some(arr) = v.get("relations").and_then(|x| x.as_array()) else {
        return rels;
    };

    for rel in arr {
        let rel_type = rel
            .get("type")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let direction = rel
            .get("direction")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let target_name = rel
            .get("artist")
            .and_then(|a| a.get("name"))
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        if target_name.is_empty() {
            continue;
        }
        let key = norm_key(target_name);
        if key == self_key {
            continue;
        }

        match rel_type.as_str() {
            "member of band" | "founder" => {
                if direction == "backward" {
                    if seen_members.insert(key) && rels.members.len() < 10 {
                        rels.members.push(target_name.to_string());
                    }
                } else if seen_member_of.insert(key) && rels.member_of.len() < 8 {
                    rels.member_of.push(target_name.to_string());
                }
            }
            "collaboration" | "instrumental supporting musician" | "vocal supporting musician" => {
                if seen_collab.insert(key) && rels.collaborators.len() < 8 {
                    rels.collaborators.push(target_name.to_string());
                }
            }
            "subgroup" | "is person" | "tribute" | "parent" | "supporting musician"
                if rels.related_projects.len() < 8 && seen_related.insert(key.clone()) =>
            {
                rels.related_projects.push(target_name.to_string());
            }
            _ => {}
        }
    }

    rels
}

fn parse_release_groups(v: &Value, max_items: usize) -> Vec<ReleaseItem> {
    let Some(arr) = v.get("release-groups").and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    let mut items: Vec<(u8, String, ReleaseItem)> = Vec::new();
    let mut seen = HashSet::new();

    for rg in arr {
        let title = rg
            .get("title")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .unwrap_or("");
        if title.is_empty() {
            continue;
        }
        let primary = rg
            .get("primary-type")
            .and_then(|x| x.as_str())
            .unwrap_or("");
        let secondary: Vec<&str> = rg
            .get("secondary-types")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();

        // Skip interviews, spokenword, DJ-mixes, compilations, live bootlegs for clean studio discography
        if secondary.iter().any(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "interview" | "spokenword" | "compilation" | "live" | "remix" | "dj-mix"
            )
        }) {
            continue;
        }

        let priority = match primary {
            "Album" => 0,
            "EP" => 1,
            "Single" => 2,
            _ => 3,
        };
        if priority > 2 {
            continue;
        }

        let key = norm_key(title);
        if !seen.insert(key) {
            continue;
        }
        let year = rg
            .get("first-release-date")
            .and_then(|x| x.as_str())
            .and_then(|s| s.get(..4))
            .map(ToString::to_string);
        let sort_year = year.clone().unwrap_or_else(|| "9999".to_string());
        items.push((
            priority,
            sort_year,
            ReleaseItem {
                title: title.to_string(),
                year,
                release_type: if primary.is_empty() {
                    None
                } else {
                    Some(primary.to_string())
                },
            },
        ));
    }

    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    items.into_iter().take(max_items).map(|(_, _, r)| r).collect()
}

pub fn is_noisy_track_title(title: &str) -> bool {
    let lower = title.trim().to_lowercase();
    lower.is_empty()
        || lower.starts_with('[')
        || lower.contains("(интервью")
        || lower.contains("(interview")
        || lower.contains("spoken word")
        || lower == "silence"
        || lower == "intro"
}
