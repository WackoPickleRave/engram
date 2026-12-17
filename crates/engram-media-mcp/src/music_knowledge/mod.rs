pub mod cache;
pub mod lastfm;
pub mod listenbrainz;
pub mod musicbrainz;
pub mod types;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::future::join_all;
use reqwest::Client;
use tracing::debug;

use crate::music_knowledge::cache::MusicCache;
use crate::music_knowledge::lastfm::{LastFmClient, DEFAULT_LASTFM_API_URL};
use crate::music_knowledge::listenbrainz::{
    round3, ListenBrainzClient, DEFAULT_LISTENBRAINZ_API_URL, DEFAULT_LISTENBRAINZ_LABS_URL,
};
use crate::music_knowledge::musicbrainz::{
    is_noisy_track_title, MusicBrainzClient, DEFAULT_MUSICBRAINZ_URL,
};
use crate::music_knowledge::types::{
    format_play_query, is_mbid, norm_key, ArtistProfileResult, ArtistRelations, ArtistSummary,
    SimilarArtistItem, SimilarMusicResult, SimilarSeedInfo, SimilarTarget, SimilarityDiversity,
    StyleArchetypeExample, StyleExplorationResult, TrackCandidate,
};

pub const DEFAULT_USER_AGENT: &str = "ENGRAM-Media-MCP/0.1.0 (https://github.com/engram)";

#[derive(Debug, Clone)]
pub struct MusicKnowledgeConfig {
    pub musicbrainz_url: String,
    pub listenbrainz_api_url: String,
    pub listenbrainz_labs_url: String,
    pub listenbrainz_token: Option<String>,
    pub lastfm_api_url: String,
    pub lastfm_api_key: Option<String>,
    pub cache_dir: Option<PathBuf>,
    pub user_agent: String,
}

impl Default for MusicKnowledgeConfig {
    fn default() -> Self {
        Self {
            musicbrainz_url: DEFAULT_MUSICBRAINZ_URL.to_string(),
            listenbrainz_api_url: DEFAULT_LISTENBRAINZ_API_URL.to_string(),
            listenbrainz_labs_url: DEFAULT_LISTENBRAINZ_LABS_URL.to_string(),
            listenbrainz_token: None,
            lastfm_api_url: DEFAULT_LASTFM_API_URL.to_string(),
            lastfm_api_key: None,
            cache_dir: Some(PathBuf::from("/var/lib/engram/data/music_knowledge_cache")),
            user_agent: DEFAULT_USER_AGENT.to_string(),
        }
    }
}

impl MusicKnowledgeConfig {
    pub fn from_env() -> Self {
        let env_non_empty = |key: &str| -> Option<String> {
            std::env::var(key)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let cache_dir = env_non_empty("MUSIC_KNOWLEDGE_CACHE_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                env_non_empty("MEDIA_CACHE_DIR").map(|p| {
                    PathBuf::from(p)
                        .parent()
                        .unwrap_or_else(|| std::path::Path::new("/var/lib/engram/data"))
                        .join("music_knowledge_cache")
                })
            })
            .or_else(|| Some(PathBuf::from("/var/lib/engram/data/music_knowledge_cache")));

        Self {
            musicbrainz_url: env_non_empty("MUSICBRAINZ_BASE_URL")
                .unwrap_or_else(|| DEFAULT_MUSICBRAINZ_URL.to_string()),
            listenbrainz_api_url: env_non_empty("LISTENBRAINZ_API_URL")
                .unwrap_or_else(|| DEFAULT_LISTENBRAINZ_API_URL.to_string()),
            listenbrainz_labs_url: env_non_empty("LISTENBRAINZ_LABS_URL")
                .unwrap_or_else(|| DEFAULT_LISTENBRAINZ_LABS_URL.to_string()),
            listenbrainz_token: env_non_empty("LISTENBRAINZ_TOKEN"),
            lastfm_api_url: env_non_empty("LASTFM_API_URL")
                .unwrap_or_else(|| DEFAULT_LASTFM_API_URL.to_string()),
            lastfm_api_key: env_non_empty("LASTFM_API_KEY"),
            cache_dir,
            user_agent: env_non_empty("MUSIC_KNOWLEDGE_USER_AGENT")
                .unwrap_or_else(|| DEFAULT_USER_AGENT.to_string()),
        }
    }
}

pub struct MusicKnowledgeService {
    mb: MusicBrainzClient,
    lb: ListenBrainzClient,
    lfm: Option<LastFmClient>,
}

impl MusicKnowledgeService {
    pub fn new(cfg: MusicKnowledgeConfig) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(9))
            .connect_timeout(Duration::from_secs(4))
            .build()?;
        let cache = Arc::new(MusicCache::new(cfg.cache_dir, 512));
        let mb = MusicBrainzClient::new(
            cfg.musicbrainz_url,
            cfg.user_agent.clone(),
            http.clone(),
            Arc::clone(&cache),
        );
        let lb = ListenBrainzClient::new(
            cfg.listenbrainz_api_url,
            cfg.listenbrainz_labs_url,
            cfg.listenbrainz_token,
            cfg.user_agent.clone(),
            http.clone(),
            Arc::clone(&cache),
        );
        let lfm = cfg.lastfm_api_key.and_then(|key| {
            LastFmClient::new(
                cfg.lastfm_api_url,
                key,
                cfg.user_agent.clone(),
                http.clone(),
                Arc::clone(&cache),
            )
        });
        Ok(Self { mb, lb, lfm })
    }

    pub fn from_env() -> Result<Self> {
        Self::new(MusicKnowledgeConfig::from_env())
    }

    /// Deep artist dossier: MusicBrainz biography/metadata/relations/releases + representative tracks + similar artists.
    pub async fn artist_profile(
        &self,
        artist_query: &str,
        include_similar: bool,
        include_top_tracks: bool,
        limit: usize,
    ) -> Result<ArtistProfileResult> {
        let query = artist_query.trim();
        let lim = limit.clamp(1, 20);
        let mut sources = BTreeSet::new();

        let resolved_mbid = if is_mbid(query) {
            Some(query.to_string())
        } else {
            match self.mb.search_artists(query, 5).await {
                Ok(hits) => {
                    if !hits.is_empty() {
                        sources.insert("musicbrainz".to_string());
                    }
                    pick_best_artist_match(query, &hits).map(|a| a.mbid.clone())
                }
                Err(err) => {
                    debug!("MusicBrainz search_artists failed for '{query}': {err}");
                    None
                }
            }
        };

        let (summary, relations, key_releases) = match resolved_mbid.as_deref() {
            Some(mbid) => match self.mb.lookup_artist(mbid).await {
                Ok(lookup) => {
                    sources.insert("musicbrainz".to_string());
                    (lookup.summary, lookup.relations, lookup.key_releases)
                }
                Err(err) => {
                    debug!("MusicBrainz lookup_artist failed for {mbid}: {err}");
                    (
                        ArtistSummary {
                            mbid: mbid.to_string(),
                            name: query.to_string(),
                            disambiguation: None,
                            artist_type: None,
                            country: None,
                            area: None,
                            active_years: None,
                            aliases: Vec::new(),
                            tags: Vec::new(),
                        },
                        ArtistRelations::default(),
                        Vec::new(),
                    )
                }
            },
            None => (
                ArtistSummary {
                    mbid: String::new(),
                    name: query.to_string(),
                    disambiguation: None,
                    artist_type: None,
                    country: None,
                    area: None,
                    active_years: None,
                    aliases: Vec::new(),
                    tags: Vec::new(),
                },
                ArtistRelations::default(),
                Vec::new(),
            ),
        };

        let mut similar_artists = Vec::new();
        let mut representative_tracks = Vec::new();

        let sim_fut = async {
            if !include_similar {
                return Vec::new();
            }
            self.collect_similar_artists(
                if summary.mbid.is_empty() {
                    None
                } else {
                    Some(summary.mbid.as_str())
                },
                &summary.name,
                &summary.tags,
                &HashSet::new(),
                lim,
            )
            .await
        };

        let tracks_fut = async {
            if !include_top_tracks {
                return Vec::new();
            }
            self.representative_tracks_for_artist(
                if summary.mbid.is_empty() {
                    None
                } else {
                    Some(summary.mbid.as_str())
                },
                &summary.name,
                lim,
            )
            .await
        };

        let (sim_res, tracks_res) = tokio::join!(sim_fut, tracks_fut);
        for item in &sim_res {
            for s in &item.sources {
                sources.insert(s.clone());
            }
        }
        for t in &tracks_res {
            for s in &t.sources {
                sources.insert(s.clone());
            }
        }
        similar_artists.extend(sim_res);
        representative_tracks.extend(tracks_res);

        let found_any = !summary.mbid.is_empty()
            || !similar_artists.is_empty()
            || !representative_tracks.is_empty();

        Ok(ArtistProfileResult {
            ok: found_any,
            artist: summary,
            relations,
            key_releases,
            representative_tracks,
            similar_artists,
            sources_used: sources.into_iter().collect(),
        })
    }

    /// Find similar tracks and/or artists from an artist seed, track seed, or current now-playing context.
    #[allow(clippy::too_many_arguments)]
    pub async fn find_similar(
        &self,
        artist: Option<&str>,
        track: Option<&str>,
        from_now_playing: bool,
        target: SimilarTarget,
        diversity: SimilarityDiversity,
        exclude_artists: &[String],
        limit: usize,
    ) -> Result<SimilarMusicResult> {
        let lim = limit.clamp(1, 25);
        let mut sources = BTreeSet::new();
        let excluded: HashSet<String> = exclude_artists
            .iter()
            .map(|a| norm_key(a))
            .filter(|k| !k.is_empty())
            .collect();

        let mut seed_artist = artist
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let seed_track = track
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        // Step 1: Resolve recording MBID if a track seed was supplied
        let mut seed_recording_mbid: Option<String> = None;
        let mut seed_tags: Vec<String> = Vec::new();
        if let Some(ref tr) = seed_track {
            let search_q = match seed_artist.as_deref() {
                Some(a) => format!("{a} {tr}"),
                None => tr.clone(),
            };
            if let Ok(hits) = self.lb.search_recordings(&search_q).await {
                if let Some(best) = pick_best_recording_hit(seed_artist.as_deref(), tr, &hits) {
                    seed_recording_mbid = Some(best.recording_mbid.clone());
                    if seed_artist.is_none() {
                        seed_artist = Some(best.artist_credit_name.clone());
                    }
                    sources.insert("listenbrainz".to_string());
                }
            }
            if seed_recording_mbid.is_none() {
                if let Ok(mb_hits) = self
                    .mb
                    .search_recording_by_artist_track(seed_artist.as_deref(), tr, 5)
                    .await
                {
                    if let Some(first) = mb_hits.first() {
                        seed_recording_mbid = first.recording_mbid.clone();
                        if seed_artist.is_none() && !first.artist.is_empty() {
                            seed_artist = Some(first.artist.clone());
                        }
                        sources.insert("musicbrainz".to_string());
                    }
                }
            }
            if let Some(ref rec_mbid) = seed_recording_mbid {
                if let Ok(tags) = self.lb.recording_tags(rec_mbid).await {
                    seed_tags.extend(tags);
                }
            }
        }

        // Step 2: Resolve artist MBID + tags from MusicBrainz
        let mut seed_artist_mbid: Option<String> = None;
        if let Some(ref artist_q) = seed_artist {
            if is_mbid(artist_q) {
                if let Ok(lookup) = self.mb.lookup_artist(artist_q).await {
                    seed_artist_mbid = Some(lookup.summary.mbid.clone());
                    seed_artist = Some(lookup.summary.name.clone());
                    for t in lookup.summary.tags {
                        if !seed_tags.contains(&t) {
                            seed_tags.push(t);
                        }
                    }
                    sources.insert("musicbrainz".to_string());
                }
            } else if let Ok(hits) = self.mb.search_artists(artist_q, 5).await {
                if let Some(best) = pick_best_artist_match(artist_q, &hits) {
                    seed_artist_mbid = Some(best.mbid.clone());
                    seed_artist = Some(best.name.clone());
                    for t in &best.tags {
                        if !seed_tags.contains(t) {
                            seed_tags.push(t.clone());
                        }
                    }
                    sources.insert("musicbrainz".to_string());
                }
            }
        }

        let mut excluded_with_seed = excluded.clone();
        if let Some(ref sa) = seed_artist {
            excluded_with_seed.insert(norm_key(sa));
        }

        // Step 3: Collect similar artists (ListenBrainz Labs + Last.fm + MB tag fallback)
        let similar_artists = if let Some(ref artist_name) = seed_artist {
            let fetch_n = match diversity {
                SimilarityDiversity::Close => lim.max(8),
                SimilarityDiversity::Balanced => (lim + 6).max(12),
                SimilarityDiversity::Discovery => (lim + 12).max(18),
            };
            let mut list = self
                .collect_similar_artists(
                    seed_artist_mbid.as_deref(),
                    artist_name,
                    &seed_tags,
                    &excluded_with_seed,
                    fetch_n,
                )
                .await;
            list = apply_artist_diversity(list, diversity, lim);
            for item in &list {
                for s in &item.sources {
                    sources.insert(s.clone());
                }
            }
            list
        } else {
            Vec::new()
        };

        // Step 4: Collect similar tracks
        let mut raw_tracks: Vec<TrackCandidate> = Vec::new();
        if target.include_tracks() {
            let include_mlhd = !matches!(diversity, SimilarityDiversity::Close);

            // 4a. Direct recording-to-recording similarity (ListenBrainz Labs + MLHD+)
            if let Some(ref rec_mbid) = seed_recording_mbid {
                if let Ok(recs) = self
                    .lb
                    .similar_recordings(rec_mbid, include_mlhd, lim * 2)
                    .await
                {
                    raw_tracks.extend(recs);
                }
            }

            // 4b. Optional Last.fm track.getSimilar
            if let (Some(lfm), Some(ref a), Some(ref t)) =
                (&self.lfm, &seed_artist, &seed_track)
            {
                if let Ok(lfm_tracks) = lfm.similar_tracks(a, t, lim * 2).await {
                    raw_tracks.extend(lfm_tracks);
                }
            }

            // 4c. Optional ListenBrainz LB Radio by artist
            if self.lb.has_token() {
                if let Some(ref a) = seed_artist {
                    let prompt = format!("artist:({a})");
                    if let Ok(radio) = self
                        .lb
                        .lb_radio(&prompt, diversity.lb_radio_mode(), lim * 2)
                        .await
                    {
                        raw_tracks.extend(radio);
                    }
                }
            }

            // 4d. Fan out to top similar artists' representative tracks when we need more variety/coverage
            if raw_tracks.len() < lim && !similar_artists.is_empty() {
                let fanout_count = match diversity {
                    SimilarityDiversity::Close => 4,
                    SimilarityDiversity::Balanced => 6,
                    SimilarityDiversity::Discovery => 8,
                };
                let futs = similar_artists.iter().take(fanout_count).map(|sa| {
                    let name = sa.name.clone();
                    let mbid = sa.mbid.clone();
                    let sim_score = sa.score;
                    async move {
                        let mut tracks = self
                            .representative_tracks_for_artist(mbid.as_deref(), &name, 2)
                            .await;
                        for tr in &mut tracks {
                            tr.score = round3((tr.score * 0.5 + sim_score * 0.5).clamp(0.1, 1.0));
                        }
                        tracks
                    }
                });
                for batch in join_all(futs).await {
                    raw_tracks.extend(batch);
                }
            }
        }

        let seed_track_norm = seed_track.as_deref().map(norm_key);
        let merged_tracks = merge_and_rank_tracks(
            raw_tracks,
            &excluded,
            seed_artist.as_deref().map(norm_key).as_deref(),
            seed_track_norm.as_deref(),
            2,
            lim,
        );
        for t in &merged_tracks {
            for s in &t.sources {
                sources.insert(s.clone());
            }
        }

        let final_artists = if target.include_artists() {
            similar_artists
        } else {
            Vec::new()
        };
        let final_tracks = if target.include_tracks() {
            merged_tracks
        } else {
            Vec::new()
        };

        let ok = !final_artists.is_empty() || !final_tracks.is_empty();

        Ok(SimilarMusicResult {
            ok,
            seed: SimilarSeedInfo {
                artist: seed_artist,
                artist_mbid: seed_artist_mbid,
                track: seed_track,
                recording_mbid: seed_recording_mbid,
                tags: seed_tags.into_iter().take(8).collect(),
                from_now_playing,
            },
            diversity: diversity.as_str().to_string(),
            similar_tracks: final_tracks,
            similar_artists: final_artists,
            sources_used: sources.into_iter().collect(),
        })
    }

    /// Explore a music style/genre/mood: returns canonical tags, related substyles,
    /// iconic archetype examples (for concise voice clarification), and ready-to-play tracks.
    pub async fn explore_style(
        &self,
        style_query: &str,
        mood: Option<&str>,
        language_or_region: Option<&str>,
        exclude_artists: &[String],
        limit: usize,
    ) -> Result<StyleExplorationResult> {
        let lim = limit.clamp(1, 20);
        let mut sources = BTreeSet::new();
        let excluded: HashSet<String> = exclude_artists
            .iter()
            .map(|a| norm_key(a))
            .filter(|k| !k.is_empty())
            .collect();

        let normalized = normalize_style_request(style_query, mood, language_or_region);
        let primary_tag = normalized
            .canonical_tags
            .first()
            .cloned()
            .unwrap_or_else(|| style_query.trim().to_lowercase());

        // Parallel fetch: related tags from ListenBrainz + archetype artists from MusicBrainz
        // + optional LB Radio / Last.fm tag tracks
        let tags_fut = self.lb.similar_tags(&primary_tag, 10);
        let artists_fut = self.mb.search_artists_by_tags(
            &normalized.canonical_tags,
            normalized.mb_region_clause.as_deref(),
            (lim * 2).max(12),
        );
        let radio_fut = async {
            if !self.lb.has_token() {
                return Vec::new();
            }
            let prompt = build_lb_tag_prompt(&normalized.canonical_tags);
            self.lb
                .lb_radio(&prompt, "easy", lim * 2)
                .await
                .unwrap_or_default()
        };
        let lfm_fut = async {
            match &self.lfm {
                Some(lfm) => lfm
                    .tag_top_tracks(&primary_tag, lim * 2)
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        };

        let (tags_res, mut artists_res, radio_tracks, lfm_tracks) =
            tokio::join!(tags_fut, artists_fut, radio_fut, lfm_fut);

        // If region-constrained MusicBrainz search returned too few artists, broaden without region
        if artists_res.as_ref().map(|v| v.len()).unwrap_or(0) < 3
            && normalized.mb_region_clause.is_some()
        {
            if let Ok(broader) = self
                .mb
                .search_artists_by_tags(&normalized.canonical_tags, None, (lim * 2).max(12))
                .await
            {
                match artists_res.as_mut() {
                    Ok(existing) => {
                        let mut seen: HashSet<String> =
                            existing.iter().map(|a| norm_key(&a.name)).collect();
                        for a in broader {
                            if seen.insert(norm_key(&a.name)) {
                                existing.push(a);
                            }
                        }
                    }
                    Err(_) => artists_res = Ok(broader),
                }
            }
        }

        let related_substyles = match tags_res {
            Ok(tags) if !tags.is_empty() => {
                sources.insert("listenbrainz".to_string());
                tags.into_iter()
                    .filter(|t| !normalized.canonical_tags.contains(t))
                    .take(6)
                    .collect::<Vec<_>>()
            }
            _ => Vec::new(),
        };

        let artists: Vec<ArtistSummary> = match artists_res {
            Ok(list) if !list.is_empty() => {
                sources.insert("musicbrainz".to_string());
                list.into_iter()
                    .filter(|a| !excluded.contains(&norm_key(&a.name)))
                    .collect()
            }
            _ => Vec::new(),
        };

        // Pick up to 5 archetype artists and fetch 1-2 representative tracks for each in parallel
        let archetype_count = artists.len().min(5);
        let track_futs = artists.iter().take(archetype_count).map(|a| {
            let mbid = a.mbid.clone();
            let name = a.name.clone();
            async move {
                let tracks = self
                    .representative_tracks_for_artist(Some(&mbid), &name, 2)
                    .await;
                (mbid, tracks)
            }
        });
        let artist_track_batches = join_all(track_futs).await;
        let mut tracks_by_mbid: HashMap<String, Vec<TrackCandidate>> = HashMap::new();
        let mut raw_tracks: Vec<TrackCandidate> = Vec::new();
        raw_tracks.extend(radio_tracks);
        raw_tracks.extend(lfm_tracks);

        for (mbid, batch) in artist_track_batches {
            for tr in &batch {
                for s in &tr.sources {
                    sources.insert(s.clone());
                }
            }
            raw_tracks.extend(batch.clone());
            tracks_by_mbid.insert(mbid, batch);
        }

        let archetype_examples: Vec<StyleArchetypeExample> = artists
            .iter()
            .take(archetype_count)
            .map(|a| {
                let sample = tracks_by_mbid
                    .get(&a.mbid)
                    .and_then(|v| v.first())
                    .map(|t| t.title.clone());
                let play_query = match sample.as_deref() {
                    Some(tr) => format_play_query(&a.name, tr),
                    None => a.name.clone(),
                };
                StyleArchetypeExample {
                    artist: a.name.clone(),
                    mbid: Some(a.mbid.clone()),
                    country: a.country.clone(),
                    active_years: a.active_years.clone(),
                    disambiguation: a.disambiguation.clone(),
                    tags: a.tags.iter().take(5).cloned().collect(),
                    sample_track: sample,
                    play_query,
                }
            })
            .collect();

        let recommended_tracks = merge_and_rank_tracks(raw_tracks, &excluded, None, None, 2, lim);
        for tr in &recommended_tracks {
            for s in &tr.sources {
                sources.insert(s.clone());
            }
        }

        let ok = !archetype_examples.is_empty() || !recommended_tracks.is_empty();

        Ok(StyleExplorationResult {
            ok,
            style_query: style_query.trim().to_string(),
            mood: mood
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            region: normalized.region_label,
            canonical_tags: normalized.canonical_tags,
            is_broad_style: normalized.is_broad_style,
            related_substyles,
            archetype_examples,
            recommended_tracks,
            sources_used: sources.into_iter().collect(),
        })
    }

    async fn collect_similar_artists(
        &self,
        artist_mbid: Option<&str>,
        artist_name: &str,
        seed_tags: &[String],
        excluded: &HashSet<String>,
        limit: usize,
    ) -> Vec<SimilarArtistItem> {
        let lb_fut = async {
            match artist_mbid.filter(|s| !s.is_empty()) {
                Some(mbid) => self.lb.similar_artists(mbid, limit * 2).await.unwrap_or_default(),
                None => Vec::new(),
            }
        };
        let lfm_fut = async {
            match &self.lfm {
                Some(lfm) => lfm
                    .similar_artists(artist_name, limit * 2)
                    .await
                    .unwrap_or_default(),
                None => Vec::new(),
            }
        };

        let (lb_list, lfm_list) = tokio::join!(lb_fut, lfm_fut);
        let mut combined = Vec::with_capacity(lb_list.len() + lfm_list.len());
        combined.extend(lb_list);
        combined.extend(lfm_list);

        // Fallback: if neither ListenBrainz nor Last.fm had neighbors (rare/new artist),
        // use MusicBrainz artists sharing the top community genre tags.
        if combined.is_empty() && !seed_tags.is_empty() {
            let top_tags: Vec<String> = seed_tags.iter().take(2).cloned().collect();
            if let Ok(mb_neighbors) = self.mb.search_artists_by_tags(&top_tags, None, limit + 4).await
            {
                let total = mb_neighbors.len().max(1) as f64;
                for (idx, a) in mb_neighbors.into_iter().enumerate() {
                    combined.push(SimilarArtistItem {
                        name: a.name,
                        mbid: Some(a.mbid),
                        disambiguation: a.disambiguation,
                        score: round3((0.7 - (idx as f64 / (total + 1.0)) * 0.35).clamp(0.2, 0.7)),
                        sources: vec!["musicbrainz_tags".to_string()],
                    });
                }
            }
        }

        merge_similar_artists(combined, excluded, Some(&norm_key(artist_name)), limit)
    }

    async fn representative_tracks_for_artist(
        &self,
        artist_mbid: Option<&str>,
        artist_name: &str,
        limit: usize,
    ) -> Vec<TrackCandidate> {
        let mut raw = Vec::new();

        // 1. Token-authenticated ListenBrainz popularity (best quality when available)
        if self.lb.has_token() {
            if let Some(mbid) = artist_mbid.filter(|s| !s.is_empty()) {
                if let Ok(top) = self.lb.top_recordings_for_artist(mbid, limit).await {
                    raw.extend(top);
                }
            }
        }

        // 2. Optional Last.fm artist.getTopTracks
        if let Some(lfm) = &self.lfm {
            if let Ok(top) = lfm.artist_top_tracks(artist_name, limit).await {
                raw.extend(top);
            }
        }

        // 3. Zero-auth ListenBrainz Labs recording search filtered strictly to this artist
        if raw.len() < limit {
            if let Ok(hits) = self.lb.search_recordings(artist_name).await {
                let target_norm = norm_key(artist_name);
                let mut rank = 0usize;
                for hit in hits {
                    let credit_norm = norm_key(&hit.artist_credit_name);
                    if !artist_credit_matches(&target_norm, &credit_norm)
                        || is_noisy_track_title(&hit.recording_name)
                    {
                        continue;
                    }
                    let score = (0.85 - (rank as f64) * 0.05).clamp(0.3, 0.85);
                    rank += 1;
                    raw.push(TrackCandidate {
                        play_query: format_play_query(artist_name, &hit.recording_name),
                        artist: artist_name.to_string(),
                        title: hit.recording_name,
                        release: hit.release_name,
                        recording_mbid: Some(hit.recording_mbid),
                        score: round3(score),
                        sources: vec!["listenbrainz".to_string()],
                    });
                    if rank >= limit * 2 {
                        break;
                    }
                }
            }
        }

        // 4. Fallback: MusicBrainz studio album recordings for this artist MBID
        if raw.len() < limit {
            if let Some(mbid) = artist_mbid.filter(|s| !s.is_empty()) {
                if let Ok(mb_recs) = self
                    .mb
                    .search_artist_album_recordings(mbid, artist_name, limit + 4)
                    .await
                {
                    raw.extend(mb_recs);
                }
            }
        }

        merge_and_rank_tracks(raw, &HashSet::new(), None, None, limit, limit)
    }
}

#[derive(Debug, Clone)]
pub struct NormalizedStyleRequest {
    pub canonical_tags: Vec<String>,
    pub mb_region_clause: Option<String>,
    pub region_label: Option<String>,
    pub is_broad_style: bool,
}

/// Normalize Russian/English style, mood, and region descriptions into canonical MusicBrainz/ListenBrainz tags.
pub fn normalize_style_request(
    style_query: &str,
    mood: Option<&str>,
    language_or_region: Option<&str>,
) -> NormalizedStyleRequest {
    let lower_style = style_query.trim().to_lowercase();
    let lower_mood = mood.map(|m| m.trim().to_lowercase()).unwrap_or_default();
    let combined = format!("{lower_style} {lower_mood}");

    let mut tags: Vec<String> = Vec::new();
    let mut inferred_region: Option<String> = None;

    // Bilingual style dictionary (ordered from more specific multi-word phrases to general genres)
    const STYLE_MAP: &[(&[&str], &str)] = &[
        (&["пост-панк", "пост панк", "постпанк", "post-punk", "post punk"], "post-punk"),
        (&["пост-рок", "пост рок", "построк", "post-rock", "post rock"], "post-rock"),
        (&["пост-метал", "post-metal", "post metal"], "post-metal"),
        (&["синтвейв", "синт-вейв", "synthwave", "retrowave", "ретровейв", "киберпанк", "cyberpunk"], "synthwave"),
        (&["дарквейв", "дарк-вейв", "darkwave", "dark wave"], "darkwave"),
        (&["колдвейв", "coldwave", "cold wave"], "coldwave"),
        (&["нью-вейв", "новая волна", "new wave"], "new wave"),
        (&["трип-хоп", "трип хоп", "трипхоп", "trip hop", "trip-hop"], "trip hop"),
        (&["лоуфай", "лоу-фай", "lo-fi", "lofi", "low-fi"], "lo-fi"),
        (&["драм-н-бэйс", "драм энд бэйс", "днб", "drum and bass", "drum & bass", "dnb"], "drum and bass"),
        (&["дип хаус", "дип-хаус", "deep house"], "deep house"),
        (&["тек хаус", "tech house"], "tech house"),
        (&["шугейз", "shoegaze"], "shoegaze"),
        (&["дрим-поп", "дримпоп", "dream pop", "dreampop"], "dream pop"),
        (&["сити-поп", "ситипоп", "city pop"], "city pop"),
        (&["к-поп", "кпоп", "k-pop", "kpop"], "k-pop"),
        (&["бритпоп", "брит-поп", "britpop"], "britpop"),
        (&["инди-рок", "инди рок", "indie rock"], "indie rock"),
        (&["инди-поп", "инди поп", "indie pop"], "indie pop"),
        (&["инди", "indie"], "indie"),
        (&["альтернативный рок", "альт-рок", "альтернатива", "alternative rock"], "alternative rock"),
        (&["прогрессивный рок", "прог-рок", "прогрок", "progressive rock", "prog rock"], "progressive rock"),
        (&["стоунер", "stoner rock", "stoner"], "stoner rock"),
        (&["дум-метал", "дум метал", "doom metal"], "doom metal"),
        (&["блэк-метал", "блэк метал", "black metal"], "black metal"),
        (&["дэт-метал", "дэт метал", "death metal"], "death metal"),
        (&["хэви-метал", "heavy metal"], "heavy metal"),
        (&["ню-метал", "nu metal", "nu-metal"], "nu metal"),
        (&["металкор", "metalcore"], "metalcore"),
        (&["метал", "металл", "metal"], "metal"),
        (&["панк-рок", "панк", "punk rock", "punk"], "punk rock"),
        (&["гранж", "grunge"], "grunge"),
        (&["русский рок", "russian rock", "советский рок"], "russian rock"),
        (&["рок", "rock"], "rock"),
        (&["эмбиент", "амбиент", "ambient"], "ambient"),
        (&["даунтемпо", "downtempo"], "downtempo"),
        (&["чиллаут", "чилаут", "chillout", "chill out", "chillwave"], "chillout"),
        (&["техно", "techno"], "techno"),
        (&["хаус", "house"], "house"),
        (&["транс", "trance"], "trance"),
        (&["дабстеп", "dubstep"], "dubstep"),
        (&["фонк", "phonk"], "phonk"),
        (&["брейкбит", "breakbeat"], "breakbeat"),
        (&["идм", "idm"], "idm"),
        (&["электроника", "электронная", "electronic", "electronica"], "electronic"),
        (&["босса-нова", "босса нова", "bossa nova"], "bossa nova"),
        (&["эйсид-джаз", "acid jazz"], "acid jazz"),
        (&["джаз", "jazz"], "jazz"),
        (&["блюз", "blues"], "blues"),
        (&["нео-соул", "neo soul", "neo-soul"], "neo soul"),
        (&["соул", "soul"], "soul"),
        (&["фанк", "funk"], "funk"),
        (&["диско", "disco"], "disco"),
        (&["хип-хоп", "хип хоп", "рэп", "hip hop", "hip-hop", "rap"], "hip hop"),
        (&["трэп", "trap"], "trap"),
        (&["рнб", "r&b", "rnb"], "rnb"),
        (&["синти-поп", "синтипоп", "synth-pop", "synthpop"], "synth-pop"),
        (&["поп", "pop"], "pop"),
        (&["классика", "классическая", "classical"], "classical"),
        (&["неоклассика", "neoclassical", "modern classical"], "modern classical"),
        (&["фолк", "folk"], "folk"),
        (&["кантри", "country"], "country"),
        (&["регги", "reggae"], "reggae"),
        (&["даб", "dub"], "dub"),
        (&["ска", "ska"], "ska"),
        (&["шансон", "chanson"], "chanson"),
        (&["саундтрек", "soundtrack", "киномузыка"], "soundtrack"),
    ];

    const MOOD_MAP: &[(&[&str], &str)] = &[
        (&["мрачн", "тёмн", "темн", "dark", "gothic", "готич"], "dark"),
        (&["меланхол", "грустн", "печальн", "melancholic", "sad"], "melancholic"),
        (&["спокойн", "расслаб", "тих", "мягк", "chill", "calm", "relax"], "chillout"),
        (&["атмосферн", "космич", "atmospheric", "dreamy"], "atmospheric"),
        (&["ночн", "вечерн", "nocturnal", "late night"], "downtempo"),
        (&["инструментальн", "без слов", "фонов", "для работы", "instrumental"], "instrumental"),
        (&["акустич", "acoustic"], "acoustic"),
    ];

    for (patterns, canonical) in STYLE_MAP {
        if patterns.iter().any(|p| contains_phrase(&combined, p)) {
            if !tags.iter().any(|t| t == canonical) {
                tags.push((*canonical).to_string());
            }
            if *canonical == "russian rock" {
                inferred_region = Some("ru".to_string());
            }
        }
    }

    // Avoid pairing overly generic parent tags alongside a matched specific subgenre
    if tags.len() > 1 {
        let has_specific_rock = tags.iter().any(|t| t != "rock" && t.contains("rock") || t == "post-punk" || t == "grunge");
        if has_specific_rock {
            tags.retain(|t| t != "rock");
        }
        let has_specific_pop = tags.iter().any(|t| t != "pop" && t.contains("pop"));
        if has_specific_pop {
            tags.retain(|t| t != "pop");
        }
        let has_specific_metal = tags.iter().any(|t| t != "metal" && t.contains("metal"));
        if has_specific_metal {
            tags.retain(|t| t != "metal");
        }
        let has_specific_indie = tags.iter().any(|t| t == "indie rock" || t == "indie pop");
        if has_specific_indie {
            tags.retain(|t| t != "indie");
        }
        if tags.iter().any(|t| t == "post-punk") {
            tags.retain(|t| t != "punk rock");
        }
        if tags.iter().any(|t| t == "deep house" || t == "tech house") {
            tags.retain(|t| t != "house");
        }
        if tags.iter().any(|t| t == "acid jazz") {
            tags.retain(|t| t != "jazz");
        }
        if tags.iter().any(|t| t == "neo soul") {
            tags.retain(|t| t != "soul");
        }
    }

    let mut has_mood = false;
    for (patterns, canonical_mood) in MOOD_MAP {
        if patterns.iter().any(|p| combined.contains(p)) {
            has_mood = true;
            if tags.is_empty() || !tags.iter().any(|t| t == canonical_mood) {
                tags.push((*canonical_mood).to_string());
            }
        }
    }

    if tags.is_empty() {
        let fallback = style_query.trim().to_lowercase();
        if !fallback.is_empty() {
            tags.push(fallback);
        }
    }

    // Region / language detection
    let region_raw = language_or_region
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if combined.contains("русск") || combined.contains("российск") || combined.contains("советск") {
                Some("ru".to_string())
            } else if combined.contains("японск") || combined.contains("japanese") {
                Some("jp".to_string())
            } else if combined.contains("француз") || combined.contains("french") {
                Some("fr".to_string())
            } else if combined.contains("британ") || combined.contains("английск") {
                Some("gb".to_string())
            } else {
                inferred_region
            }
        });

    let (mb_region_clause, region_label) = match region_raw.as_deref() {
        Some("ru" | "rus" | "russia" | "россия" | "русский" | "русская" | "рус") => (
            Some("country:RU OR country:BY OR tag:russian".to_string()),
            Some("RU".to_string()),
        ),
        Some("us" | "usa" | "сша" | "америка") => (Some("country:US".to_string()), Some("US".to_string())),
        Some("uk" | "gb" | "england" | "великобритания") => {
            (Some("country:GB".to_string()), Some("GB".to_string()))
        }
        Some("jp" | "jpn" | "japan" | "япония") => (Some("country:JP".to_string()), Some("JP".to_string())),
        Some("fr" | "fra" | "france" | "франция") => (Some("country:FR".to_string()), Some("FR".to_string())),
        Some("de" | "deu" | "germany" | "германия") => {
            (Some("country:DE".to_string()), Some("DE".to_string()))
        }
        Some("kr" | "korea" | "корея") => (Some("country:KR".to_string()), Some("KR".to_string())),
        Some(other) if other.len() == 2 && other.chars().all(|c| c.is_ascii_alphabetic()) => {
            let up = other.to_ascii_uppercase();
            (Some(format!("country:{up}")), Some(up))
        }
        _ => (None, None),
    };

    const BROAD_STYLES: &[&str] = &[
        "rock",
        "electronic",
        "jazz",
        "pop",
        "hip hop",
        "metal",
        "post-punk",
        "indie",
        "indie rock",
        "ambient",
        "techno",
        "house",
        "classical",
        "folk",
        "blues",
        "soul",
        "funk",
        "punk rock",
        "alternative rock",
        "russian rock",
        "synthwave",
    ];
    let primary = tags.first().map(String::as_str).unwrap_or("");
    let is_broad_style = BROAD_STYLES.contains(&primary) && !has_mood;

    NormalizedStyleRequest {
        canonical_tags: tags.into_iter().take(3).collect(),
        mb_region_clause,
        region_label,
        is_broad_style,
    }
}

fn contains_phrase(haystack: &str, needle: &str) -> bool {
    if needle.contains(' ') || needle.contains('-') || needle.contains('&') {
        return haystack.contains(needle);
    }
    // Keep hyphens inside tokens so "панк" doesn't match "пост-панк", "поп" doesn't match "синти-поп",
    // and "ска" doesn't match "москва".
    haystack
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .any(|tok| tok == needle)
}

fn build_lb_tag_prompt(tags: &[String]) -> String {
    tags.iter()
        .take(2)
        .map(|t| format!("tag:({t})"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn pick_best_artist_match<'a>(query: &str, hits: &'a [ArtistSummary]) -> Option<&'a ArtistSummary> {
    let q_norm = norm_key(query);
    hits.iter()
        .find(|a| norm_key(&a.name) == q_norm)
        .or_else(|| {
            hits.iter()
                .find(|a| a.aliases.iter().any(|al| norm_key(al) == q_norm))
        })
        .or_else(|| hits.first())
}

fn pick_best_recording_hit<'a>(
    artist: Option<&str>,
    track: &str,
    hits: &'a [listenbrainz::RecordingSearchHit],
) -> Option<&'a listenbrainz::RecordingSearchHit> {
    let track_norm = norm_key(track);
    let artist_norm = artist.map(norm_key).filter(|s| !s.is_empty());

    hits.iter()
        .max_by_key(|h| {
            let mut score = 0i32;
            let h_track = norm_key(&h.recording_name);
            let h_artist = norm_key(&h.artist_credit_name);
            if h_track == track_norm {
                score += 100;
            } else if h_track.contains(&track_norm) {
                score += 40;
            }
            if let Some(ref an) = artist_norm {
                if artist_credit_matches(an, &h_artist) {
                    score += 120;
                }
            }
            if h.release_name.is_some() {
                score += 10;
            }
            if is_noisy_track_title(&h.recording_name) {
                score -= 80;
            }
            score
        })
}

fn artist_credit_matches(target_norm: &str, credit_norm: &str) -> bool {
    if target_norm.is_empty() || credit_norm.is_empty() {
        return false;
    }
    credit_norm == target_norm
        || credit_norm.starts_with(&format!("{target_norm} "))
        || credit_norm.ends_with(&format!(" {target_norm}"))
        || (target_norm.len() >= 5 && credit_norm.contains(target_norm))
}

/// Merge and deduplicate similar artists across multiple providers with consensus boost.
pub fn merge_similar_artists(
    items: Vec<SimilarArtistItem>,
    excluded: &HashSet<String>,
    seed_artist_norm: Option<&str>,
    limit: usize,
) -> Vec<SimilarArtistItem> {
    let mut by_key: HashMap<String, SimilarArtistItem> = HashMap::new();
    for item in items {
        let key = norm_key(&item.name);
        if key.is_empty()
            || excluded.contains(&key)
            || seed_artist_norm.is_some_and(|s| s == key)
        {
            continue;
        }
        match by_key.get_mut(&key) {
            Some(existing) => {
                // Multi-source consensus boost
                let combined = (existing.score.max(item.score) + 0.18 * existing.score.min(item.score))
                    .clamp(0.05, 1.0);
                existing.score = round3(combined);
                if existing.mbid.is_none() {
                    existing.mbid = item.mbid;
                }
                if existing.disambiguation.is_none() {
                    existing.disambiguation = item.disambiguation;
                }
                for s in item.sources {
                    if !existing.sources.contains(&s) {
                        existing.sources.push(s);
                    }
                }
            }
            None => {
                by_key.insert(key, item);
            }
        }
    }

    let mut out: Vec<SimilarArtistItem> = by_key.into_values().collect();
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.name.cmp(&b.name))
    });
    out.truncate(limit);
    out
}

fn apply_artist_diversity(
    mut artists: Vec<SimilarArtistItem>,
    diversity: SimilarityDiversity,
    limit: usize,
) -> Vec<SimilarArtistItem> {
    match diversity {
        SimilarityDiversity::Close | SimilarityDiversity::Balanced => {
            artists.truncate(limit);
            artists
        }
        SimilarityDiversity::Discovery => {
            // In discovery mode, skip the top 2 most obvious mainstream overlaps when we have plenty of candidates.
            if artists.len() > limit + 3 {
                artists.drain(0..2);
            }
            artists.truncate(limit);
            artists
        }
    }
}

/// Merge, deduplicate, and diversify track candidates across providers.
pub fn merge_and_rank_tracks(
    items: Vec<TrackCandidate>,
    excluded_artists: &HashSet<String>,
    seed_artist_norm: Option<&str>,
    seed_track_norm: Option<&str>,
    max_per_artist: usize,
    limit: usize,
) -> Vec<TrackCandidate> {
    let mut by_key: HashMap<String, TrackCandidate> = HashMap::new();
    for item in items {
        let a_key = norm_key(&item.artist);
        let t_key = norm_key(&item.title);
        if a_key.is_empty() || t_key.is_empty() || excluded_artists.contains(&a_key) {
            continue;
        }
        if let (Some(sa), Some(st)) = (seed_artist_norm, seed_track_norm) {
            if a_key == sa && t_key == st {
                continue;
            }
        }
        let composite = format!("{a_key}::{t_key}");
        match by_key.get_mut(&composite) {
            Some(existing) => {
                let combined = (existing.score.max(item.score) + 0.15 * existing.score.min(item.score))
                    .clamp(0.05, 1.0);
                existing.score = round3(combined);
                if existing.recording_mbid.is_none() {
                    existing.recording_mbid = item.recording_mbid;
                }
                if existing.release.is_none() {
                    existing.release = item.release;
                }
                for s in item.sources {
                    if !existing.sources.contains(&s) {
                        existing.sources.push(s);
                    }
                }
            }
            None => {
                by_key.insert(composite, item);
            }
        }
    }

    let mut ranked: Vec<TrackCandidate> = by_key.into_values().collect();
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.artist.cmp(&b.artist))
            .then_with(|| a.title.cmp(&b.title))
    });

    let cap = max_per_artist.max(1);
    let mut artist_counts: HashMap<String, usize> = HashMap::new();
    let mut out = Vec::with_capacity(limit);
    let mut overflow = Vec::new();

    for tr in ranked {
        let ak = norm_key(&tr.artist);
        let count = artist_counts.entry(ak).or_insert(0);
        if *count < cap {
            *count += 1;
            out.push(tr);
            if out.len() >= limit {
                break;
            }
        } else {
            overflow.push(tr);
        }
    }

    if out.len() < limit {
        for tr in overflow {
            out.push(tr);
            if out.len() >= limit {
                break;
            }
        }
    }

    out
}
