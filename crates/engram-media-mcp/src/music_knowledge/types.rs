use serde::{Deserialize, Serialize};

/// Diversity level controlling how close vs adventurous recommendations are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SimilarityDiversity {
    Close,
    #[default]
    Balanced,
    Discovery,
}

impl SimilarityDiversity {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("close") | Some("tight") | Some("strict") | Some("easy") => Self::Close,
            Some("discovery") | Some("wide") | Some("hard") | Some("adventurous") => {
                Self::Discovery
            }
            _ => Self::Balanced,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::Balanced => "balanced",
            Self::Discovery => "discovery",
        }
    }

    pub fn lb_radio_mode(&self) -> &'static str {
        match self {
            Self::Close => "easy",
            Self::Balanced => "medium",
            Self::Discovery => "hard",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SimilarTarget {
    #[default]
    Both,
    Tracks,
    Artists,
}

impl SimilarTarget {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("tracks") | Some("track") | Some("recordings") => Self::Tracks,
            Some("artists") | Some("artist") => Self::Artists,
            _ => Self::Both,
        }
    }

    pub fn include_tracks(&self) -> bool {
        matches!(self, Self::Both | Self::Tracks)
    }

    pub fn include_artists(&self) -> bool {
        matches!(self, Self::Both | Self::Artists)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistSummary {
    pub mbid: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disambiguation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_years: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ArtistRelations {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_of: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collaborators: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_projects: Vec<String>,
}

impl ArtistRelations {
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
            && self.member_of.is_empty()
            && self.collaborators.is_empty()
            && self.related_projects.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseItem {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackCandidate {
    pub artist: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording_mbid: Option<String>,
    pub score: f64,
    pub sources: Vec<String>,
    pub play_query: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarArtistItem {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disambiguation: Option<String>,
    pub score: f64,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistProfileResult {
    pub ok: bool,
    pub artist: ArtistSummary,
    #[serde(skip_serializing_if = "ArtistRelations::is_empty")]
    pub relations: ArtistRelations,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_releases: Vec<ReleaseItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub representative_tracks: Vec<TrackCandidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub similar_artists: Vec<SimilarArtistItem>,
    pub sources_used: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarSeedInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_mbid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording_mbid: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub from_now_playing: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarMusicResult {
    pub ok: bool,
    pub seed: SimilarSeedInfo,
    pub diversity: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub similar_tracks: Vec<TrackCandidate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub similar_artists: Vec<SimilarArtistItem>,
    pub sources_used: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StyleArchetypeExample {
    pub artist: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_years: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disambiguation: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_track: Option<String>,
    pub play_query: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StyleExplorationResult {
    pub ok: bool,
    pub style_query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mood: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    pub canonical_tags: Vec<String>,
    pub is_broad_style: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_substyles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub archetype_examples: Vec<StyleArchetypeExample>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommended_tracks: Vec<TrackCandidate>,
    pub sources_used: Vec<String>,
}

/// Format a standard `"Artist - Title"` query for playback tools.
pub fn format_play_query(artist: &str, title: &str) -> String {
    let a = artist.trim();
    let t = title.trim();
    if a.is_empty() {
        t.to_string()
    } else if t.is_empty() {
        a.to_string()
    } else {
        format!("{a} - {t}")
    }
}

/// Normalize text for deduplication and case-insensitive matching.
pub fn norm_key(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Check if a string looks like a canonical UUID (MusicBrainz MBID).
pub fn is_mbid(raw: &str) -> bool {
    let s = raw.trim();
    if s.len() != 36 {
        return false;
    }
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}
