//! Native ENGRAM Semantic Memory Engine backed by Qdrant Sparse Concept Vectors
//! and GPT-assigned weighted knowledge graph edges (Topics, Episodes, Facts, Profile).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, RwLock};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::{atomic_write_file, MemoryConfig};
use crate::memory::{
    load_profile_instructions, redact_secrets, truncate_utf8_safe, MemoryGraphEdge,
    MemoryGraphNode, MemoryGraphResponse, MemoryGraphStats, MemoryNoteResponse, NoteReadError,
    MAX_VAULT_NOTE_READ_BYTES,
};
use crate::state::StateStore;

pub const SPARSE_VECTOR_NAME: &str = "concepts";
pub const PROFILE_NODE_ID: &str = "profile:owner";
pub const SEMANTIC_BRIDGE_THRESHOLD: f32 = 0.44;
pub const MAX_SEMANTIC_BRIDGES_PER_NODE: usize = 2;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WeightedEdge {
    pub target: String,
    #[serde(default = "default_weight")]
    pub weight: f32,
    #[serde(default)]
    pub relation: String,
}

fn default_weight() -> f32 {
    0.75
}

fn default_importance() -> f32 {
    0.7
}

fn default_one() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticMemoryNode {
    pub id: String,
    pub group: String, // "profile" | "topic" | "episode" | "memory"
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub body: String,
    #[serde(default = "default_importance")]
    pub importance: f32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub concepts: BTreeMap<String, f32>,
    #[serde(default)]
    pub edges: Vec<WeightedEdge>,
    #[serde(default)]
    pub superseded: bool,
    #[serde(default)]
    pub superseded_by: Option<String>,
    #[serde(default = "default_one")]
    pub mention_count: u32,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseVector {
    pub indices: Vec<u32>,
    pub values: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryNeighborPreview {
    pub id: String,
    pub group: String,
    pub title: String,
    pub summary: String,
    pub relation: String,
    pub weight: f32,
    pub importance: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemorySearchHit {
    pub id: String,
    pub group: String,
    pub title: String,
    pub summary: String,
    pub score: f32,
    pub importance: f32,
    pub superseded: bool,
    pub tags: Vec<String>,
    pub top_concepts: Vec<(String, f32)>,
    pub neighbors: Vec<MemoryNeighborPreview>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertMemoryInput {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default = "default_memory_group")]
    pub group: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub body: String,
    #[serde(default = "default_importance")]
    pub importance: f32,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub concepts: BTreeMap<String, f32>,
    #[serde(default)]
    pub edges: Vec<WeightedEdge>,
    #[serde(default)]
    pub supersedes: Vec<String>,
}

fn default_memory_group() -> String {
    "memory".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkMemoryInput {
    pub source: String,
    pub target: String,
    #[serde(default = "default_weight")]
    pub weight: f32,
    #[serde(default)]
    pub relation: String,
}

/// Deterministic UUIDv5-style point ID derived from logical `node_id` so Qdrant upserts
/// are idempotent while preserving human-readable IDs (`topic:...`, `episode:...`, `memory:...`).
pub fn point_uuid_for_id(node_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"engram-qdrant-node:");
    hasher.update(node_id.trim().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50; // version 5
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    Uuid::from_bytes(bytes).to_string()
}

/// Normalizes a logical node ID with a clean prefix (`topic:`, `episode:`, `memory:`, `profile:`).
pub fn normalize_node_id(raw_id: Option<&str>, group: &str, title: &str) -> String {
    let norm_group = normalize_group(group);
    if norm_group == "profile" {
        return PROFILE_NODE_ID.to_string();
    }
    if let Some(raw) = raw_id.map(str::trim).filter(|s| !s.is_empty()) {
        if raw.eq_ignore_ascii_case("ENGRAM/Profile")
            || raw.eq_ignore_ascii_case("ENGRAM/Profile.md")
            || raw.eq_ignore_ascii_case("profile")
        {
            return PROFILE_NODE_ID.to_string();
        }
        if let Some((prefix, rest)) = raw.split_once(':') {
            let p = normalize_group(prefix);
            let slug = slugify_id(rest);
            if !slug.is_empty() {
                return format!("{p}:{slug}");
            }
        }
        let slug = slugify_id(raw);
        if !slug.is_empty() {
            return format!("{norm_group}:{slug}");
        }
    }

    let slug = slugify_id(title);
    if slug.is_empty() || norm_group == "episode" {
        let short = &Uuid::new_v4().simple().to_string()[..8];
        if slug.is_empty() {
            format!("{norm_group}:{short}")
        } else {
            let capped: String = slug.chars().take(36).collect();
            format!("{norm_group}:{capped}-{short}")
        }
    } else {
        format!("{norm_group}:{slug}")
    }
}

pub fn normalize_group(group: &str) -> &'static str {
    match group.trim().to_ascii_lowercase().as_str() {
        "profile" => "profile",
        "topic" | "topics" | "theme" | "cluster" => "topic",
        "episode" | "episodes" | "conversation" | "dialogue" | "chat" | "history" => "episode",
        _ => "memory",
    }
}

pub fn slugify_id(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.trim().chars() {
        let lower = ch.to_lowercase().next().unwrap_or(ch);
        let mapped = match lower {
            'ё' => "e",
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' => "i",
            'й' => "y",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "kh",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shch",
            'ъ' | 'ь' => "",
            'ы' => "y",
            'э' => "e",
            'ю' => "yu",
            'я' => "ya",
            c if c.is_ascii_alphanumeric() => {
                out.push(c);
                prev_dash = false;
                continue;
            }
            _ => {
                if !prev_dash && !out.is_empty() {
                    out.push('-');
                    prev_dash = true;
                }
                continue;
            }
        };
        if !mapped.is_empty() {
            out.push_str(mapped);
            prev_dash = false;
        }
    }
    let trimmed = out.trim_matches('-');
    trimmed.chars().take(48).collect::<String>().trim_end_matches('-').to_string()
}

fn hash_feature_bucket(feature: &str) -> u32 {
    let mut hasher = Sha256::new();
    hasher.update(feature.as_bytes());
    let digest = hasher.finalize();
    let raw = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]);
    (raw & 0x3FFF_FFFF).max(1)
}

fn is_stopword(token: &str) -> bool {
    matches!(
        token,
        "и" | "в" | "во" | "не" | "что" | "он" | "на" | "я" | "с" | "со" | "как" | "а"
            | "то" | "все" | "она" | "так" | "его" | "но" | "да" | "ты" | "к" | "у"
            | "же" | "вы" | "за" | "бы" | "по" | "только" | "ее" | "мне" | "было"
            | "вот" | "от" | "меня" | "еще" | "нет" | "о" | "из" | "ему" | "теперь"
            | "когда" | "даже" | "ну" | "вдруг" | "ли" | "если" | "уже" | "или" | "ни"
            | "быть" | "был" | "него" | "до" | "вас" | "нибудь" | "опять" | "уж" | "вам"
            | "для" | "мы" | "тебя" | "их" | "чем" | "была" | "сам" | "чтоб" | "без"
            | "будто" | "чего" | "раз" | "тоже" | "себе" | "под" | "будет" | "ж" | "тогда"
            | "кто" | "этот" | "того" | "потому" | "этого" | "какой" | "совсем" | "ним"
            | "здесь" | "этом" | "один" | "почти" | "мой" | "тем" | "чтобы" | "нее"
            | "сейчас" | "были" | "куда" | "зачем" | "всех" | "про" | "при" | "над"
            | "the" | "and" | "for" | "with" | "that" | "this" | "from" | "are" | "was"
    )
}

/// Lightweight Russian + English stemmer so inflected forms ("колонка"/"колонке"/"колонку",
/// "акустика"/"акустики") map to identical sparse concept dimensions without an external model.
pub fn stem_token(raw: &str) -> String {
    let norm: String = raw
        .chars()
        .map(|c| {
            let l = c.to_lowercase().next().unwrap_or(c);
            if l == 'ё' {
                'е'
            } else {
                l
            }
        })
        .filter(|c| c.is_alphanumeric())
        .collect();
    let char_count = norm.chars().count();
    if char_count <= 3 {
        return norm;
    }

    const RU_SUFFIXES: &[&str] = &[
        "иями", "ями", "ами", "его", "ого", "ему", "ому", "ыми", "ими", "ейш", "айш",
        "аться", "яться", "ться", "иях", "иям", "ием", "ах", "ях", "ов", "ев", "ей",
        "ий", "ый", "ой", "ая", "яя", "ое", "ее", "ые", "ие", "ам", "ям", "ом", "ем",
        "ую", "юю", "ть", "ти", "ал", "ил", "ла", "ли", "ло", "ен", "на", "но", "ны",
        "а", "я", "у", "ю", "е", "и", "ы", "о", "ь",
    ];

    for suffix in RU_SUFFIXES {
        if let Some(stripped) = norm.strip_suffix(suffix) {
            if stripped.chars().count() >= 3 {
                return stripped.to_string();
            }
        }
    }

    const EN_SUFFIXES: &[&str] = &["ing", "ers", "ies", "ed", "er", "es", "s"];
    for suffix in EN_SUFFIXES {
        if let Some(stripped) = norm.strip_suffix(suffix) {
            if stripped.chars().count() >= 3 && stripped.is_ascii() {
                return stripped.to_string();
            }
        }
    }

    norm
}

fn tokenize_stems(text: &str, max_tokens: usize) -> Vec<String> {
    let mut out = Vec::new();
    for part in text.split(|c: char| !c.is_alphanumeric()) {
        if part.is_empty() {
            continue;
        }
        let lower: String = part
            .chars()
            .map(|c| {
                let l = c.to_lowercase().next().unwrap_or(c);
                if l == 'ё' {
                    'е'
                } else {
                    l
                }
            })
            .collect();
        if lower.chars().count() < 2 || is_stopword(&lower) {
            continue;
        }
        let stem = stem_token(&lower);
        if stem.chars().count() >= 2 {
            out.push(stem);
            if out.len() >= max_tokens {
                break;
            }
        }
    }
    out
}

fn push_weighted_feature(acc: &mut BTreeMap<u32, f32>, feature: &str, weight: f32) {
    if !weight.is_finite() || weight <= 0.01 || feature.is_empty() {
        return;
    }
    let idx = hash_feature_bucket(feature);
    let entry = acc.entry(idx).or_insert(0.0);
    if weight > *entry {
        *entry = weight;
    }
}

fn add_text_features(acc: &mut BTreeMap<u32, f32>, text: &str, base_weight: f32, max_tokens: usize) {
    let stems = tokenize_stems(text, max_tokens);
    for (i, stem) in stems.iter().enumerate() {
        push_weighted_feature(acc, &format!("s:{stem}"), base_weight);
        let chars: Vec<char> = stem.chars().collect();
        if chars.len() >= 5 {
            for win in chars.windows(4).take(6) {
                let gram: String = win.iter().collect();
                push_weighted_feature(acc, &format!("g:{gram}"), base_weight * 0.34);
            }
        }
        if i + 1 < stems.len() {
            let next = &stems[i + 1];
            push_weighted_feature(acc, &format!("bi:{stem}_{next}"), base_weight * 0.65);
        }
    }
}

/// Builds a Qdrant Sparse Vector driven primarily by GPT-assigned `concepts` weights,
/// reinforced by title, tags, and summary stems for instant <1ms Russian/English retrieval.
pub fn build_document_sparse_vector(node: &SemanticMemoryNode) -> SparseVector {
    let mut acc: BTreeMap<u32, f32> = BTreeMap::new();

    for (concept, &raw_w) in &node.concepts {
        let w = raw_w.clamp(0.05, 1.0);
        let stems = tokenize_stems(concept, 6);
        if stems.len() > 1 {
            let phrase = stems.join("_");
            push_weighted_feature(&mut acc, &format!("p:{phrase}"), w * 3.2);
        }
        for stem in &stems {
            push_weighted_feature(&mut acc, &format!("s:{stem}"), w * 2.6);
            let chars: Vec<char> = stem.chars().collect();
            if chars.len() >= 5 {
                for win in chars.windows(4).take(6) {
                    let gram: String = win.iter().collect();
                    push_weighted_feature(&mut acc, &format!("g:{gram}"), w * 0.75);
                }
            }
        }
    }

    add_text_features(&mut acc, &node.title, 1.65, 24);
    for tag in &node.tags {
        add_text_features(&mut acc, tag, 1.5, 8);
    }
    add_text_features(&mut acc, &node.summary, 0.95, 64);
    add_text_features(&mut acc, &node.body, 0.38, 120);

    let importance_boost = (0.55 + 0.65 * node.importance.clamp(0.05, 1.0))
        * if node.superseded { 0.35 } else { 1.0 };

    let mut indices = Vec::with_capacity(acc.len());
    let mut values = Vec::with_capacity(acc.len());
    for (idx, val) in acc {
        let scaled = (val * importance_boost * 1000.0).round() / 1000.0;
        if scaled > 0.01 {
            indices.push(idx);
            values.push(scaled);
        }
    }

    if indices.is_empty() {
        indices.push(1);
        values.push(0.05);
    }

    SparseVector { indices, values }
}

/// Builds a Qdrant Sparse Vector for a live user/agent search query in <0.2ms.
pub fn build_query_sparse_vector(query: &str, extra_concepts: Option<&BTreeMap<String, f32>>) -> SparseVector {
    let mut acc: BTreeMap<u32, f32> = BTreeMap::new();
    add_text_features(&mut acc, query, 1.4, 48);

    let stems = tokenize_stems(query, 12);
    if stems.len() >= 2 {
        for pair in stems.windows(2) {
            push_weighted_feature(&mut acc, &format!("p:{}_{}", pair[0], pair[1]), 1.6);
        }
    }

    if let Some(concepts) = extra_concepts {
        for (c, &w) in concepts {
            add_text_features(&mut acc, c, w.clamp(0.1, 1.0) * 1.8, 8);
        }
    }

    let mut indices = Vec::with_capacity(acc.len());
    let mut values = Vec::with_capacity(acc.len());
    for (idx, val) in acc {
        indices.push(idx);
        values.push(val);
    }
    SparseVector { indices, values }
}

pub fn sparse_dot_product(a: &SparseVector, b: &SparseVector) -> f32 {
    let mut i = 0;
    let mut j = 0;
    let mut sum = 0.0f32;
    while i < a.indices.len() && j < b.indices.len() {
        match a.indices[i].cmp(&b.indices[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                sum += a.values[i] * b.values[j];
                i += 1;
                j += 1;
            }
        }
    }
    sum
}

/// Computes normalized cosine similarity strictly over GPT-assigned semantic concepts & tags
/// so related Topics/Episodes/Facts form subtle semantic bridges on the graph.
pub fn concept_similarity(a: &SemanticMemoryNode, b: &SemanticMemoryNode) -> f32 {
    let mut map_a: BTreeMap<String, f32> = BTreeMap::new();
    let mut map_b: BTreeMap<String, f32> = BTreeMap::new();

    for (k, &w) in &a.concepts {
        for s in tokenize_stems(k, 6) {
            let e = map_a.entry(s).or_insert(0.0);
            *e = e.max(w.clamp(0.05, 1.0));
        }
    }
    for t in &a.tags {
        for s in tokenize_stems(t, 4) {
            let e = map_a.entry(s).or_insert(0.0);
            *e = e.max(0.65);
        }
    }

    for (k, &w) in &b.concepts {
        for s in tokenize_stems(k, 6) {
            let e = map_b.entry(s).or_insert(0.0);
            *e = e.max(w.clamp(0.05, 1.0));
        }
    }
    for t in &b.tags {
        for s in tokenize_stems(t, 4) {
            let e = map_b.entry(s).or_insert(0.0);
            *e = e.max(0.65);
        }
    }

    if map_a.is_empty() || map_b.is_empty() {
        return 0.0;
    }

    let norm_a: f32 = map_a.values().map(|v| v * v).sum::<f32>().sqrt();
    let norm_b: f32 = map_b.values().map(|v| v * v).sum::<f32>().sqrt();
    if norm_a <= 1e-6 || norm_b <= 1e-6 {
        return 0.0;
    }

    let mut dot = 0.0f32;
    for (k, &va) in &map_a {
        if let Some(&vb) = map_b.get(k) {
            dot += va * vb;
        }
    }
    (dot / (norm_a * norm_b)).clamp(0.0, 1.0)
}

#[derive(Default, Serialize, Deserialize)]
struct PersistedMemoryCache {
    nodes: Vec<SemanticMemoryNode>,
    #[serde(default)]
    dirty_ids: Vec<String>,
}

/// Thread-safe Qdrant Semantic Memory Store with local write-through mirror for zero-latency
/// graph rendering, resilient offline/test operation, and automatic Qdrant sync.
pub struct QdrantMemoryStore {
    config: MemoryConfig,
    http: Client,
    state: Option<StateStore>,
    collection_ready: AtomicBool,
    nodes: RwLock<BTreeMap<String, SemanticMemoryNode>>,
    dirty_ids: Mutex<BTreeSet<String>>,
}

impl QdrantMemoryStore {
    pub fn new(config: MemoryConfig, state: Option<StateStore>) -> Arc<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_millis(2500))
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| Client::new());

        let mut initial_nodes = BTreeMap::new();
        let mut initial_dirty = BTreeSet::new();
        if let Ok(raw) = fs::read_to_string(&config.semantic_cache_file) {
            if let Ok(parsed) = serde_json::from_str::<PersistedMemoryCache>(&raw) {
                for n in parsed.nodes {
                    initial_nodes.insert(n.id.clone(), n);
                }
                for id in parsed.dirty_ids {
                    initial_dirty.insert(id);
                }
            }
        }

        Arc::new(Self {
            config,
            http,
            state,
            collection_ready: AtomicBool::new(false),
            nodes: RwLock::new(initial_nodes),
            dirty_ids: Mutex::new(initial_dirty),
        })
    }

    fn qdrant_base(&self) -> String {
        self.config.qdrant_url.trim_end_matches('/').to_string()
    }

    fn apply_qdrant_auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let key = self.config.qdrant_api_key.expose().trim();
        if key.is_empty() {
            req
        } else {
            req.header("api-key", key)
        }
    }

    fn report_health(&self, status: &str, detail: impl Into<String>) {
        if let Some(st) = &self.state {
            st.set_service_health("qdrant", status, detail.into());
        }
    }

    /// Bootstraps Qdrant collection, pulls persisted Qdrant points into memory mirror,
    /// flushes any locally cached dirty points, and syncs `Profile.md`.
    pub async fn initialize(&self) {
        self.sync_profile_from_vault().await;

        if self.config.qdrant_mock {
            self.collection_ready.store(true, Ordering::SeqCst);
            self.report_health("mock", "Running in QDRANT_MOCK mode");
            return;
        }

        match self.ensure_collection().await {
            Ok(()) => {
                if let Err(err) = self.hydrate_from_qdrant().await {
                    warn!("Failed to scroll existing points from Qdrant: {err}");
                }
                self.flush_dirty_to_qdrant().await;
                let count = self.nodes.read().await.len();
                self.report_health(
                    "ok",
                    format!(
                        "Connected ({}/{}, {} nodes)",
                        self.qdrant_base(),
                        self.config.qdrant_collection,
                        count
                    ),
                );
                info!(
                    "Qdrant semantic memory ready: {}/{} ({count} nodes)",
                    self.qdrant_base(),
                    self.config.qdrant_collection
                );
            }
            Err(err) => {
                warn!(
                    "Qdrant unavailable at {} ({err}); operating on local mirror until Qdrant is reachable",
                    self.qdrant_base()
                );
                self.report_health(
                    "degraded",
                    format!("Qdrant unreachable ({}); local cache active", self.qdrant_base()),
                );
            }
        }
    }

    async fn ensure_collection(&self) -> anyhow::Result<()> {
        if self.config.qdrant_mock || self.collection_ready.load(Ordering::SeqCst) {
            return Ok(());
        }
        let url = format!(
            "{}/collections/{}",
            self.qdrant_base(),
            self.config.qdrant_collection
        );
        let check = self.apply_qdrant_auth(self.http.get(&url)).send().await?;
        if check.status().is_success() {
            self.collection_ready.store(true, Ordering::SeqCst);
            return Ok(());
        }
        if check.status() != StatusCode::NOT_FOUND {
            let status = check.status();
            let txt = check.text().await.unwrap_or_default();
            anyhow::bail!("GET collection returned {status}: {txt}");
        }

        let create_body = json!({
            "vectors": {},
            "sparse_vectors": {
                SPARSE_VECTOR_NAME: {
                    "modifier": "idf"
                }
            }
        });
        let create = self
            .apply_qdrant_auth(self.http.put(&url))
            .json(&create_body)
            .send()
            .await?;
        if !create.status().is_success() {
            let status = create.status();
            let txt = create.text().await.unwrap_or_default();
            anyhow::bail!("PUT collection returned {status}: {txt}");
        }

        self.collection_ready.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn hydrate_from_qdrant(&self) -> anyhow::Result<()> {
        let url = format!(
            "{}/collections/{}/points/scroll",
            self.qdrant_base(),
            self.config.qdrant_collection
        );
        let mut offset: Value = Value::Null;
        let mut loaded = Vec::new();

        for _ in 0..25 {
            let mut body = json!({
                "limit": 200,
                "with_payload": true,
                "with_vector": false
            });
            if !offset.is_null() {
                body["offset"] = offset.clone();
            }
            let resp = self
                .apply_qdrant_auth(self.http.post(&url))
                .json(&body)
                .send()
                .await?;
            if !resp.status().is_success() {
                let status = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                anyhow::bail!("Qdrant scroll failed ({status}): {txt}");
            }
            let data: Value = resp.json().await?;
            if let Some(points) = data
                .get("result")
                .and_then(|r| r.get("points"))
                .and_then(|p| p.as_array())
            {
                for pt in points {
                    if let Some(payload) = pt.get("payload") {
                        if let Ok(node) = serde_json::from_value::<SemanticMemoryNode>(payload.clone()) {
                            loaded.push(node);
                        }
                    }
                }
            }
            let next_offset = data
                .get("result")
                .and_then(|r| r.get("next_page_offset"))
                .cloned()
                .unwrap_or(Value::Null);
            if next_offset.is_null() {
                break;
            }
            offset = next_offset;
        }

        if !loaded.is_empty() {
            let dirty = self.dirty_ids.lock().await.clone();
            let mut guard = self.nodes.write().await;
            for node in loaded {
                if !dirty.contains(&node.id) {
                    guard.insert(node.id.clone(), node);
                }
            }
        }
        self.persist_cache().await;
        Ok(())
    }

    async fn push_nodes_to_qdrant(&self, batch: &[SemanticMemoryNode]) -> anyhow::Result<()> {
        if batch.is_empty() || self.config.qdrant_mock {
            return Ok(());
        }
        self.ensure_collection().await?;

        let points: Vec<Value> = batch
            .iter()
            .map(|node| {
                let sv = build_document_sparse_vector(node);
                json!({
                    "id": point_uuid_for_id(&node.id),
                    "vector": {
                        SPARSE_VECTOR_NAME: {
                            "indices": sv.indices,
                            "values": sv.values,
                        }
                    },
                    "payload": serde_json::to_value(node).unwrap_or_else(|_| json!({}))
                })
            })
            .collect();

        let url = format!(
            "{}/collections/{}/points?wait=true",
            self.qdrant_base(),
            self.config.qdrant_collection
        );
        let resp = self
            .apply_qdrant_auth(self.http.put(&url))
            .json(&json!({ "points": points }))
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            self.collection_ready.store(false, Ordering::SeqCst);
            anyhow::bail!("Qdrant upsert failed ({status}): {txt}");
        }
        self.report_health(
            "ok",
            format!("Connected ({}/{})", self.qdrant_base(), self.config.qdrant_collection),
        );
        Ok(())
    }

    async fn flush_dirty_to_qdrant(&self) {
        if self.config.qdrant_mock {
            return;
        }
        let ids: Vec<String> = self.dirty_ids.lock().await.iter().cloned().collect();
        if ids.is_empty() {
            return;
        }
        let batch: Vec<SemanticMemoryNode> = {
            let guard = self.nodes.read().await;
            ids.iter().filter_map(|id| guard.get(id).cloned()).collect()
        };
        if batch.is_empty() {
            self.dirty_ids.lock().await.clear();
            return;
        }
        match self.push_nodes_to_qdrant(&batch).await {
            Ok(()) => {
                let mut dirty = self.dirty_ids.lock().await;
                for id in &ids {
                    dirty.remove(id);
                }
                drop(dirty);
                self.persist_cache().await;
            }
            Err(err) => {
                warn!("Deferred Qdrant sync failed ({} pending nodes): {err}", batch.len());
            }
        }
    }

    /// Verifies that every node ID in `ids` was durably synced to Qdrant (retrying dirty IDs once).
    /// Returns `Err` if Qdrant is unreachable or rejected the upsert so callers can avoid advancing
    /// consolidation watermarks prematurely.
    pub async fn verify_nodes_synced(&self, ids: &[String]) -> anyhow::Result<()> {
        if self.config.qdrant_mock || ids.is_empty() {
            return Ok(());
        }
        let dirty_subset: Vec<String> = {
            let dirty = self.dirty_ids.lock().await;
            ids.iter()
                .filter(|id| dirty.contains(id.as_str()))
                .cloned()
                .collect()
        };
        if dirty_subset.is_empty() {
            return Ok(());
        }
        let batch: Vec<SemanticMemoryNode> = {
            let guard = self.nodes.read().await;
            dirty_subset
                .iter()
                .filter_map(|id| guard.get(id).cloned())
                .collect()
        };
        if batch.is_empty() {
            return Ok(());
        }
        self.push_nodes_to_qdrant(&batch).await?;
        {
            let mut dirty = self.dirty_ids.lock().await;
            for id in &dirty_subset {
                dirty.remove(id);
            }
        }
        self.persist_cache().await;
        Ok(())
    }

    async fn persist_cache(&self) {
        let nodes: Vec<SemanticMemoryNode> = self.nodes.read().await.values().cloned().collect();
        let dirty_ids: Vec<String> = self.dirty_ids.lock().await.iter().cloned().collect();
        let payload = PersistedMemoryCache { nodes, dirty_ids };
        if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
            let path = self.config.semantic_cache_file.clone();
            let _ = tokio::task::spawn_blocking(move || atomic_write_file(&path, &bytes)).await;
        }
    }

    async fn commit_batch(&self, updated: Vec<SemanticMemoryNode>) {
        if updated.is_empty() {
            return;
        }
        let ids: Vec<String> = updated.iter().map(|n| n.id.clone()).collect();
        {
            let mut guard = self.nodes.write().await;
            for node in &updated {
                guard.insert(node.id.clone(), node.clone());
            }
        }
        if !self.config.qdrant_mock {
            if let Err(err) = self.push_nodes_to_qdrant(&updated).await {
                warn!("Qdrant upsert deferred to retry queue: {err}");
                let mut dirty = self.dirty_ids.lock().await;
                for id in ids {
                    dirty.insert(id);
                }
            }
        }
        self.persist_cache().await;
    }

    /// Syncs `ENGRAM/Profile.md` (when customized) into `profile:owner` in Qdrant.
    pub async fn sync_profile_from_vault(&self) {
        let vault_path = &self.config.obsidian_vault_path;
        let Some(profile_md) = load_profile_instructions(vault_path) else {
            return;
        };
        let clean_md = redact_secrets(&profile_md);
        let now = Utc::now().to_rfc3339();

        let existing = self.nodes.read().await.get(PROFILE_NODE_ID).cloned();
        let summary = clean_md
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with("---") && !t.starts_with('#') && !t.starts_with("tags:")
            })
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");

        let node = SemanticMemoryNode {
            id: PROFILE_NODE_ID.to_string(),
            group: "profile".to_string(),
            title: "Профиль владельца".to_string(),
            summary: truncate_utf8_safe(&summary, 280),
            body: clean_md,
            importance: 1.0,
            tags: vec!["профиль".to_string(), "владелец".to_string()],
            concepts: existing
                .as_ref()
                .map(|e| e.concepts.clone())
                .unwrap_or_else(|| {
                    BTreeMap::from([
                        ("владелец".to_string(), 1.0),
                        ("профиль".to_string(), 0.95),
                        ("предпочтения".to_string(), 0.85),
                    ])
                }),
            edges: existing.as_ref().map(|e| e.edges.clone()).unwrap_or_default(),
            superseded: false,
            superseded_by: None,
            mention_count: existing.as_ref().map(|e| e.mention_count).unwrap_or(1),
            created_at: existing.map(|e| e.created_at).unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        self.commit_batch(vec![node]).await;
    }

    /// Inserts or merges a single memory node (`topic`, `episode`, `memory`, `profile`),
    /// blending GPT-assigned concept weights, deduplicating weighted edges, and handling `supersedes`.
    pub async fn upsert_node(&self, input: UpsertMemoryInput) -> SemanticMemoryNode {
        let group = normalize_group(&input.group).to_string();
        let title = redact_secrets(input.title.trim());
        let id = normalize_node_id(input.id.as_deref(), &group, &title);
        let now = Utc::now().to_rfc3339();

        let existing = self.nodes.read().await.get(&id).cloned();
        let mut concepts = existing
            .as_ref()
            .map(|e| e.concepts.clone())
            .unwrap_or_default();
        for (raw_k, raw_w) in input.concepts {
            let k = redact_secrets(raw_k.trim()).to_lowercase();
            if k.is_empty() {
                continue;
            }
            let w = raw_w.clamp(0.05, 1.0);
            concepts
                .entry(k)
                .and_modify(|old| *old = (*old * 0.4 + w * 0.6).max(w))
                .or_insert(w);
        }

        let mut tag_set: BTreeSet<String> = existing
            .as_ref()
            .map(|e| e.tags.iter().cloned().collect())
            .unwrap_or_default();
        for t in input.tags {
            let clean = t.trim().trim_start_matches('#').to_lowercase();
            if !clean.is_empty() {
                tag_set.insert(clean);
            }
        }

        let mut edge_map: BTreeMap<String, WeightedEdge> = BTreeMap::new();
        if let Some(ex) = &existing {
            for e in &ex.edges {
                edge_map.insert(e.target.clone(), e.clone());
            }
        }
        for raw_e in input.edges {
            let target = normalize_existing_or_slug(&raw_e.target, &self.nodes).await;
            if target.is_empty() || target == id {
                continue;
            }
            let weight = raw_e.weight.clamp(0.05, 1.0);
            let relation = redact_secrets(raw_e.relation.trim());
            edge_map
                .entry(target.clone())
                .and_modify(|old| {
                    old.weight = old.weight.max(weight);
                    if !relation.is_empty() {
                        old.relation = relation.clone();
                    }
                })
                .or_insert(WeightedEdge {
                    target,
                    weight,
                    relation,
                });
        }

        let mut superseded_updates = Vec::new();
        for old_raw in &input.supersedes {
            let old_id = normalize_existing_or_slug(old_raw, &self.nodes).await;
            if old_id.is_empty() || old_id == id {
                continue;
            }
            edge_map.insert(
                old_id.clone(),
                WeightedEdge {
                    target: old_id.clone(),
                    weight: 0.7,
                    relation: "обновляет факт".to_string(),
                },
            );
            if let Some(mut old_node) = self.nodes.read().await.get(&old_id).cloned() {
                old_node.superseded = true;
                old_node.superseded_by = Some(id.clone());
                old_node.importance = old_node.importance.min(0.18);
                old_node.updated_at = now.clone();
                superseded_updates.push(old_node);
            }
        }

        let clean_summary = redact_secrets(input.summary.trim());
        let clean_body = redact_secrets(input.body.trim());

        let summary = if !clean_summary.is_empty() {
            clean_summary
        } else if let Some(ex) = &existing {
            ex.summary.clone()
        } else {
            truncate_utf8_safe(&clean_body, 260)
        };

        let body = if !clean_body.is_empty() {
            clean_body
        } else if let Some(ex) = &existing {
            ex.body.clone()
        } else {
            summary.clone()
        };

        let importance = if let Some(ex) = &existing {
            (ex.importance * 0.35 + input.importance.clamp(0.05, 1.0) * 0.65)
                .max(input.importance.clamp(0.05, 1.0))
        } else {
            input.importance.clamp(0.05, 1.0)
        };

        let node = SemanticMemoryNode {
            id: id.clone(),
            group,
            title: if title.is_empty() {
                existing
                    .as_ref()
                    .map(|e| e.title.clone())
                    .unwrap_or_else(|| id.clone())
            } else {
                title
            },
            summary,
            body,
            importance,
            tags: tag_set.into_iter().collect(),
            concepts,
            edges: edge_map.into_values().collect(),
            superseded: false,
            superseded_by: None,
            mention_count: existing.as_ref().map(|e| e.mention_count + 1).unwrap_or(1),
            created_at: existing.map(|e| e.created_at).unwrap_or_else(|| now.clone()),
            updated_at: now,
        };

        let mut batch = superseded_updates;
        batch.push(node.clone());
        self.commit_batch(batch).await;
        node
    }

    /// Creates or updates a weighted relationship edge between two existing nodes.
    pub async fn link_nodes(&self, link: LinkMemoryInput) -> anyhow::Result<bool> {
        let src_id = normalize_existing_or_slug(&link.source, &self.nodes).await;
        let dst_id = normalize_existing_or_slug(&link.target, &self.nodes).await;
        if src_id.is_empty() || dst_id.is_empty() || src_id == dst_id {
            return Ok(false);
        }

        let Some(mut src_node) = self.nodes.read().await.get(&src_id).cloned() else {
            return Ok(false);
        };
        let dst_exists = self.nodes.read().await.contains_key(&dst_id);
        if !dst_exists {
            return Ok(false);
        }

        let w = link.weight.clamp(0.05, 1.0);
        let rel = redact_secrets(link.relation.trim());
        if let Some(existing) = src_node.edges.iter_mut().find(|e| e.target == dst_id) {
            existing.weight = w;
            if !rel.is_empty() {
                existing.relation = rel;
            }
        } else {
            src_node.edges.push(WeightedEdge {
                target: dst_id,
                weight: w,
                relation: rel,
            });
        }
        src_node.updated_at = Utc::now().to_rfc3339();
        self.commit_batch(vec![src_node]).await;
        Ok(true)
    }

    pub async fn get_node(&self, id: &str) -> Option<SemanticMemoryNode> {
        let resolved = normalize_existing_or_slug(id, &self.nodes).await;
        self.nodes.read().await.get(&resolved).cloned()
    }

    /// Normalizes a raw node ID / title using the same resolution logic as `upsert_node`
    /// and `link_nodes` so callers track the exact canonical key used in `dirty_ids`.
    pub async fn resolve_node_id(&self, raw: &str) -> String {
        normalize_existing_or_slug(raw, &self.nodes).await
    }

    pub async fn node_count(&self) -> usize {
        self.nodes.read().await.len()
    }

    /// Searches Qdrant sparse concept vectors and expands 1-hop GPT-weighted neighbors.
    pub async fn search(
        &self,
        query: &str,
        limit: usize,
        group_filter: Option<&str>,
        include_neighbors: bool,
    ) -> Vec<MemorySearchHit> {
        let capped_limit = limit.clamp(1, 30);
        let filter_norm = group_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_group);

        let qvec = build_query_sparse_vector(query, None);
        if qvec.indices.is_empty() {
            return self.top_important_hits(capped_limit, filter_norm, include_neighbors).await;
        }

        // Try live Qdrant query API first when connected, falling back seamlessly to in-memory mirror.
        let mut raw_scores: Vec<(String, f32)> = Vec::new();
        if !self.config.qdrant_mock && self.collection_ready.load(Ordering::SeqCst) {
            if let Ok(qdrant_hits) = self.query_qdrant_sparse(&qvec, capped_limit * 3).await {
                raw_scores = qdrant_hits;
            }
        }

        let snapshot = self.nodes.read().await;
        if raw_scores.is_empty() {
            for node in snapshot.values() {
                let dvec = build_document_sparse_vector(node);
                let score = sparse_dot_product(&qvec, &dvec);
                if score > 0.05 {
                    raw_scores.push((node.id.clone(), score));
                }
            }
        }

        let adj = build_bidirectional_neighbors(&snapshot);
        let mut ranked: Vec<(f32, &SemanticMemoryNode)> = raw_scores
            .into_iter()
            .filter_map(|(id, raw_score)| {
                let node = snapshot.get(&id)?;
                if let Some(gf) = filter_norm {
                    if node.group != gf {
                        return None;
                    }
                }
                let effective = raw_score
                    * (0.65 + 0.55 * node.importance)
                    * if node.superseded { 0.3 } else { 1.0 };
                Some((effective, node))
            })
            .collect();

        ranked.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        ranked.truncate(capped_limit);

        ranked
            .into_iter()
            .map(|(score, node)| format_search_hit(node, score, include_neighbors, &snapshot, &adj))
            .collect()
    }

    async fn top_important_hits(
        &self,
        limit: usize,
        filter_norm: Option<&str>,
        include_neighbors: bool,
    ) -> Vec<MemorySearchHit> {
        let snapshot = self.nodes.read().await;
        let adj = build_bidirectional_neighbors(&snapshot);
        let mut list: Vec<&SemanticMemoryNode> = snapshot
            .values()
            .filter(|n| filter_norm.is_none_or(|gf| n.group == gf))
            .collect();
        list.sort_by(|a, b| {
            let sa = a.importance * if a.superseded { 0.25 } else { 1.0 };
            let sb = b.importance * if b.superseded { 0.25 } else { 1.0 };
            sb.partial_cmp(&sa)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        list.truncate(limit);
        list.into_iter()
            .map(|n| format_search_hit(n, n.importance, include_neighbors, &snapshot, &adj))
            .collect()
    }

    async fn query_qdrant_sparse(
        &self,
        qvec: &SparseVector,
        limit: usize,
    ) -> anyhow::Result<Vec<(String, f32)>> {
        let url = format!(
            "{}/collections/{}/points/query",
            self.qdrant_base(),
            self.config.qdrant_collection
        );
        let body = json!({
            "using": SPARSE_VECTOR_NAME,
            "query": {
                "indices": qvec.indices,
                "values": qvec.values,
            },
            "limit": limit,
            "with_payload": ["id"],
            "with_vectors": false
        });
        let resp = self
            .apply_qdrant_auth(self.http.post(&url))
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Qdrant query status {}", resp.status());
        }
        let data: Value = resp.json().await?;
        let mut out = Vec::new();
        if let Some(points) = data
            .get("result")
            .and_then(|r| r.get("points").or(Some(r)))
            .and_then(|p| p.as_array())
        {
            for pt in points {
                let score = pt.get("score").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32;
                if let Some(id) = pt
                    .get("payload")
                    .and_then(|p| p.get("id"))
                    .and_then(|v| v.as_str())
                {
                    out.push((id.to_string(), score));
                }
            }
        }
        Ok(out)
    }

    /// Returns a compact context snapshot of existing Topics & related Facts so background GPT
    /// reuses existing Topic/Fact IDs and assigns coherent graph weights.
    pub async fn context_for_consolidation(&self, dialogue_text: &str) -> String {
        let topics = self.top_important_hits(18, Some("topic"), false).await;
        let related = self.search(dialogue_text, 12, None, false).await;

        let mut lines = Vec::new();
        if !topics.is_empty() {
            lines.push("Существующие темы (переиспользуй их id, если разговор относится к ним):".to_string());
            for t in &topics {
                lines.push(format!(
                    "- `{}` — {} (важность {:.2}): {}",
                    t.id, t.title, t.importance, t.summary
                ));
            }
        }
        let seen_topics: HashSet<&str> = topics.iter().map(|t| t.id.as_str()).collect();
        let extra: Vec<&MemorySearchHit> = related
            .iter()
            .filter(|h| !seen_topics.contains(h.id.as_str()) && h.id != PROFILE_NODE_ID)
            .collect();
        if !extra.is_empty() {
            lines.push("\nПохожие существующие факты и беседы (для связей или пометки устаревших в superseded_ids):".to_string());
            for h in extra {
                lines.push(format!(
                    "- `{}` [{}] — {} (важность {:.2}): {}",
                    h.id, h.group, h.title, h.importance, h.summary
                ));
            }
        }
        if lines.is_empty() {
            "База памяти пока пуста — создай первые темы и факты с нуля.".to_string()
        } else {
            lines.join("\n")
        }
    }

    /// Assembles the interactive weighted semantic graph for `/api/memory/graph`.
    pub async fn build_graph(&self) -> MemoryGraphResponse {
        self.sync_profile_from_vault().await;
        self.flush_dirty_to_qdrant().await;

        let snapshot = self.nodes.read().await;
        let mut all_tags: BTreeSet<String> = BTreeSet::new();
        let mut topics_count = 0usize;
        let mut episodes_count = 0usize;
        let mut facts_count = 0usize;

        for node in snapshot.values() {
            for t in &node.tags {
                all_tags.insert(t.clone());
            }
            match node.group.as_str() {
                "topic" => topics_count += 1,
                "episode" => episodes_count += 1,
                "memory" => facts_count += 1,
                _ => {}
            }
        }

        // 1. Explicit GPT-assigned weighted edges (deduplicating undirected pairs by max weight).
        let mut pair_edges: BTreeMap<(String, String), MemoryGraphEdge> = BTreeMap::new();
        for node in snapshot.values() {
            for e in &node.edges {
                if !snapshot.contains_key(&e.target) || e.target == node.id {
                    continue;
                }
                let canonical = if node.id <= e.target {
                    (node.id.clone(), e.target.clone())
                } else {
                    (e.target.clone(), node.id.clone())
                };
                let kind = classify_edge_kind(&e.relation);
                let candidate = MemoryGraphEdge {
                    source: node.id.clone(),
                    target: e.target.clone(),
                    kind,
                    weight: e.weight.clamp(0.05, 1.0),
                    relation: e.relation.clone(),
                };
                match pair_edges.get(&canonical) {
                    Some(prev) if prev.weight >= candidate.weight => {}
                    _ => {
                        pair_edges.insert(canonical, candidate);
                    }
                }
            }
        }

        // Connect `profile:owner` to top topics if profile exists and has no edges yet.
        if snapshot.contains_key(PROFILE_NODE_ID) {
            let has_profile_edge = pair_edges
                .keys()
                .any(|(a, b)| a == PROFILE_NODE_ID || b == PROFILE_NODE_ID);
            if !has_profile_edge {
                let mut top_topics: Vec<&SemanticMemoryNode> =
                    snapshot.values().filter(|n| n.group == "topic").collect();
                top_topics.sort_by(|a, b| {
                    b.importance
                        .partial_cmp(&a.importance)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                for t in top_topics.into_iter().take(4) {
                    let canonical = if PROFILE_NODE_ID <= t.id.as_str() {
                        (PROFILE_NODE_ID.to_string(), t.id.clone())
                    } else {
                        (t.id.clone(), PROFILE_NODE_ID.to_string())
                    };
                    pair_edges.insert(
                        canonical,
                        MemoryGraphEdge {
                            source: PROFILE_NODE_ID.to_string(),
                            target: t.id.clone(),
                            kind: "profile_link".to_string(),
                            weight: (t.importance * 0.85).clamp(0.4, 0.9),
                            relation: "интерес владельца".to_string(),
                        },
                    );
                }
            }
        }

        // 2. Semantic concept bridges between non-directly-connected nodes sharing strong GPT concepts.
        let candidates: Vec<&SemanticMemoryNode> = snapshot
            .values()
            .filter(|n| n.group != "profile" && !n.superseded)
            .collect();
        let mut bridge_counts: HashMap<String, usize> = HashMap::new();
        let mut potential_bridges: Vec<(f32, String, String)> = Vec::new();

        for i in 0..candidates.len() {
            for j in (i + 1)..candidates.len() {
                let a = candidates[i];
                let b = candidates[j];
                let canonical = if a.id <= b.id {
                    (a.id.clone(), b.id.clone())
                } else {
                    (b.id.clone(), a.id.clone())
                };
                if pair_edges.contains_key(&canonical) {
                    continue;
                }
                let sim = concept_similarity(a, b);
                if sim >= SEMANTIC_BRIDGE_THRESHOLD {
                    potential_bridges.push((sim, a.id.clone(), b.id.clone()));
                }
            }
        }
        potential_bridges.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        for (sim, a_id, b_id) in potential_bridges {
            let ca = bridge_counts.get(&a_id).copied().unwrap_or(0);
            let cb = bridge_counts.get(&b_id).copied().unwrap_or(0);
            if ca >= MAX_SEMANTIC_BRIDGES_PER_NODE || cb >= MAX_SEMANTIC_BRIDGES_PER_NODE {
                continue;
            }
            let canonical = if a_id <= b_id {
                (a_id.clone(), b_id.clone())
            } else {
                (b_id.clone(), a_id.clone())
            };
            pair_edges.insert(
                canonical,
                MemoryGraphEdge {
                    source: a_id.clone(),
                    target: b_id.clone(),
                    kind: "semantic".to_string(),
                    weight: (sim * 0.85).clamp(0.3, 0.85),
                    relation: format!("похожий смысл ({:.0}%)", sim * 100.0),
                },
            );
            *bridge_counts.entry(a_id).or_insert(0) += 1;
            *bridge_counts.entry(b_id).or_insert(0) += 1;
        }

        let edges: Vec<MemoryGraphEdge> = pair_edges.into_values().collect();
        let mut degrees: HashMap<String, usize> = HashMap::new();
        for e in &edges {
            *degrees.entry(e.source.clone()).or_insert(0) += 1;
            *degrees.entry(e.target.clone()).or_insert(0) += 1;
        }

        let nodes: Vec<MemoryGraphNode> = snapshot
            .values()
            .map(|n| MemoryGraphNode {
                id: n.id.clone(),
                path: n.id.clone(),
                title: n.title.clone(),
                group: n.group.clone(),
                tags: n.tags.clone(),
                updated_at: Some(n.updated_at.clone()),
                size_bytes: n.body.len() as u64,
                unresolved: false,
                degree: degrees.get(&n.id).copied().unwrap_or(0),
                importance: n.importance,
                summary: n.summary.clone(),
                superseded: n.superseded,
                mention_count: n.mention_count,
            })
            .collect();

        MemoryGraphResponse {
            ok: true,
            vault_path: format!("qdrant://{}/{}", self.qdrant_base(), self.config.qdrant_collection),
            stats: MemoryGraphStats {
                notes: nodes.len(),
                links: edges.len(),
                tags: all_tags.len(),
                history: episodes_count,
                topics: topics_count,
                episodes: episodes_count,
                facts: facts_count,
            },
            nodes,
            edges,
        }
    }

    /// Formats a rich Markdown view for the dashboard side-panel or MCP `memory_get_node`.
    pub async fn read_node_markdown(&self, id_or_path: &str) -> Result<MemoryNoteResponse, NoteReadError> {
        let trimmed = id_or_path.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(NoteReadError::InvalidPath("empty id".to_string()));
        }

        let lookup_id = if trimmed == "ENGRAM/Profile.md" || trimmed == "ENGRAM/Profile" {
            PROFILE_NODE_ID.to_string()
        } else {
            normalize_existing_or_slug(trimmed, &self.nodes).await
        };

        let snapshot = self.nodes.read().await;
        let Some(node) = snapshot.get(&lookup_id) else {
            return Err(NoteReadError::NotFound);
        };
        let adj = build_bidirectional_neighbors(&snapshot);
        Ok(render_node_note_response(node, &snapshot, &adj))
    }
}

fn classify_edge_kind(relation: &str) -> String {
    let lower = relation.to_lowercase();
    if lower.contains("обновл") || lower.contains("замен") || lower.contains("устар") {
        "supersedes".to_string()
    } else if lower.contains("обсужд") || lower.contains("бесед") || lower.contains("выявл") {
        "episode_link".to_string()
    } else {
        "weighted".to_string()
    }
}

async fn normalize_existing_or_slug(
    raw: &str,
    nodes_lock: &RwLock<BTreeMap<String, SemanticMemoryNode>>,
) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let guard = nodes_lock.read().await;
    if guard.contains_key(trimmed) {
        return trimmed.to_string();
    }
    let lower = trimmed.to_lowercase();
    if let Some(found) = guard.keys().find(|k| k.to_lowercase() == lower) {
        return found.clone();
    }
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        let candidate = format!("{}:{}", normalize_group(prefix), slugify_id(rest));
        if guard.contains_key(&candidate) {
            return candidate;
        }
        return candidate;
    }
    let slug = slugify_id(trimmed);
    for grp in ["topic", "memory", "episode"] {
        let candidate = format!("{grp}:{slug}");
        if guard.contains_key(&candidate) {
            return candidate;
        }
    }
    if !slug.is_empty() {
        format!("topic:{slug}")
    } else {
        String::new()
    }
}

fn build_bidirectional_neighbors(
    snapshot: &BTreeMap<String, SemanticMemoryNode>,
) -> HashMap<String, Vec<(String, f32, String)>> {
    let mut adj: HashMap<String, BTreeMap<String, (f32, String)>> = HashMap::new();
    for node in snapshot.values() {
        for e in &node.edges {
            if !snapshot.contains_key(&e.target) || e.target == node.id {
                continue;
            }
            adj.entry(node.id.clone())
                .or_default()
                .entry(e.target.clone())
                .and_modify(|(w, r)| {
                    if e.weight > *w {
                        *w = e.weight;
                        if !e.relation.is_empty() {
                            *r = e.relation.clone();
                        }
                    }
                })
                .or_insert((e.weight, e.relation.clone()));

            adj.entry(e.target.clone())
                .or_default()
                .entry(node.id.clone())
                .and_modify(|(w, r)| {
                    if e.weight > *w {
                        *w = e.weight;
                        if !e.relation.is_empty() {
                            *r = e.relation.clone();
                        }
                    }
                })
                .or_insert((e.weight, e.relation.clone()));
        }
    }

    adj.into_iter()
        .map(|(k, map)| {
            let mut list: Vec<(String, f32, String)> =
                map.into_iter().map(|(t, (w, r))| (t, w, r)).collect();
            list.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            (k, list)
        })
        .collect()
}

fn format_search_hit(
    node: &SemanticMemoryNode,
    score: f32,
    include_neighbors: bool,
    snapshot: &BTreeMap<String, SemanticMemoryNode>,
    adj: &HashMap<String, Vec<(String, f32, String)>>,
) -> MemorySearchHit {
    let mut top_concepts: Vec<(String, f32)> =
        node.concepts.iter().map(|(k, &v)| (k.clone(), v)).collect();
    top_concepts.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    top_concepts.truncate(8);

    let neighbors = if include_neighbors {
        adj.get(&node.id)
            .into_iter()
            .flatten()
            .filter(|(_, w, _)| *w >= 0.35)
            .take(6)
            .filter_map(|(nid, w, rel)| {
                let nb = snapshot.get(nid)?;
                Some(MemoryNeighborPreview {
                    id: nb.id.clone(),
                    group: nb.group.clone(),
                    title: nb.title.clone(),
                    summary: nb.summary.clone(),
                    relation: rel.clone(),
                    weight: *w,
                    importance: nb.importance,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    MemorySearchHit {
        id: node.id.clone(),
        group: node.group.clone(),
        title: node.title.clone(),
        summary: node.summary.clone(),
        score: (score * 1000.0).round() / 1000.0,
        importance: node.importance,
        superseded: node.superseded,
        tags: node.tags.clone(),
        top_concepts,
        neighbors,
        updated_at: node.updated_at.clone(),
    }
}

fn render_node_note_response(
    node: &SemanticMemoryNode,
    snapshot: &BTreeMap<String, SemanticMemoryNode>,
    adj: &HashMap<String, Vec<(String, f32, String)>>,
) -> MemoryNoteResponse {
    let mut md = String::new();

    if node.superseded {
        if let Some(by) = &node.superseded_by {
            md.push_str(&format!(
                "> [!warning] Факт устарел и заменён узлом [[{by}]]\n\n"
            ));
        } else {
            md.push_str("> [!warning] Факт помечен как устаревший\n\n");
        }
    }

    md.push_str(&format!(
        "**Важность GPT:** `{:.0}%` · **Упоминаний:** `{}`\n\n",
        node.importance * 100.0,
        node.mention_count
    ));

    if !node.summary.is_empty() && node.summary != node.body {
        md.push_str(&format!("### Суть\n{}\n\n", node.summary));
    }

    if !node.body.is_empty() {
        if node.group == "episode" {
            md.push_str("### Содержание беседы\n");
        } else if !node.summary.is_empty() && node.summary != node.body {
            md.push_str("### Подробности\n");
        }
        md.push_str(&node.body);
        md.push_str("\n\n");
    }

    if !node.concepts.is_empty() {
        let mut concepts: Vec<(&String, &f32)> = node.concepts.iter().collect();
        concepts.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap_or(std::cmp::Ordering::Equal));
        let formatted: Vec<String> = concepts
            .into_iter()
            .take(10)
            .map(|(k, w)| format!("`{k}: {:.2}`", w))
            .collect();
        md.push_str(&format!("### Веса смыслов (Qdrant Sparse)\n{}\n\n", formatted.join(" · ")));
    }

    if let Some(neighbors) = adj.get(&node.id).filter(|n| !n.is_empty()) {
        md.push_str("### Взвешенные связи графа\n");
        for (nid, w, rel) in neighbors.iter().take(12) {
            if let Some(nb) = snapshot.get(nid) {
                let rel_label = if rel.is_empty() {
                    "связано"
                } else {
                    rel.as_str()
                };
                md.push_str(&format!(
                    "- [[{}|{}]] — *{}* (`вес {:.2}`)\n",
                    nb.id, nb.title, rel_label, w
                ));
            }
        }
    }

    let content = truncate_utf8_safe(&redact_secrets(&md), MAX_VAULT_NOTE_READ_BYTES);
    MemoryNoteResponse {
        ok: true,
        path: node.id.clone(),
        title: node.title.clone(),
        group: node.group.clone(),
        tags: node.tags.clone(),
        updated_at: Some(node.updated_at.clone()),
        content,
    }
}

pub fn demo_semantic_memory_graph() -> MemoryGraphResponse {
    let nodes = vec![
        MemoryGraphNode {
            id: PROFILE_NODE_ID.to_string(),
            path: PROFILE_NODE_ID.to_string(),
            title: "Профиль владельца".to_string(),
            group: "profile".to_string(),
            tags: vec!["профиль".to_string(), "дом".to_string()],
            updated_at: Some("2026-12-04T09:00:00Z".to_string()),
            size_bytes: 420,
            unresolved: false,
            degree: 2,
            importance: 1.0,
            summary: "Предпочтения владельца по звуку, музыке и умному дому.".to_string(),
            superseded: false,
            mention_count: 5,
        },
        MemoryGraphNode {
            id: "topic:zvuk-i-dsp".to_string(),
            path: "topic:zvuk-i-dsp".to_string(),
            title: "Звук и акустика Станции".to_string(),
            group: "topic".to_string(),
            tags: vec!["звук".to_string(), "dsp".to_string()],
            updated_at: Some("2026-12-04T08:45:00Z".to_string()),
            size_bytes: 580,
            unresolved: false,
            degree: 4,
            importance: 0.94,
            summary: "Эквализация комнаты через CamillaDSP и настройка плотного баса без гула.".to_string(),
            superseded: false,
            mention_count: 4,
        },
        MemoryGraphNode {
            id: "topic:muzyka-i-utro".to_string(),
            path: "topic:muzyka-i-utro".to_string(),
            title: "Музыка и утренние ритуалы".to_string(),
            group: "topic".to_string(),
            tags: vec!["музыка".to_string(), "утро".to_string()],
            updated_at: Some("2026-12-04T08:30:00Z".to_string()),
            size_bytes: 490,
            unresolved: false,
            degree: 4,
            importance: 0.88,
            summary: "Утренний джаз и фильтр-кофе около 08:30.".to_string(),
            superseded: false,
            mention_count: 3,
        },
        MemoryGraphNode {
            id: "episode:jazz-bass-eq".to_string(),
            path: "episode:jazz-bass-eq".to_string(),
            title: "Беседа: гул баса на утреннем джазе".to_string(),
            group: "episode".to_string(),
            tags: vec!["звук".to_string(), "джаз".to_string()],
            updated_at: Some("2026-12-04T08:40:00Z".to_string()),
            size_bytes: 760,
            unresolved: false,
            degree: 3,
            importance: 0.82,
            summary: "Обсудили резонанс контрабаса утром и подрезали 60 Гц в профиле комнаты.".to_string(),
            superseded: false,
            mention_count: 1,
        },
        MemoryGraphNode {
            id: "memory:camilladsp-60hz".to_string(),
            path: "memory:camilladsp-60hz".to_string(),
            title: "Фильтр резонанса 60 Гц".to_string(),
            group: "memory".to_string(),
            tags: vec!["dsp".to_string(), "акустика".to_string()],
            updated_at: Some("2026-12-04T08:42:00Z".to_string()),
            size_bytes: 340,
            unresolved: false,
            degree: 2,
            importance: 0.86,
            summary: "В углу комнаты резонирует 60 Гц; ослабляем на -4.5 дБ в CamillaDSP.".to_string(),
            superseded: false,
            mention_count: 2,
        },
        MemoryGraphNode {
            id: "memory:filter-coffee-jazz".to_string(),
            path: "memory:filter-coffee-jazz".to_string(),
            title: "Фильтр-кофе и спокойный джаз утром".to_string(),
            group: "memory".to_string(),
            tags: vec!["привычки".to_string(), "утро".to_string()],
            updated_at: Some("2026-12-03T08:30:00Z".to_string()),
            size_bytes: 310,
            unresolved: false,
            degree: 1,
            importance: 0.80,
            summary: "По утрам около 08:30 пьёт фильтр-кофе без сахара под инструментальный джаз.".to_string(),
            superseded: false,
            mention_count: 2,
        },
    ];

    let edges = vec![
        MemoryGraphEdge {
            source: PROFILE_NODE_ID.to_string(),
            target: "topic:zvuk-i-dsp".to_string(),
            kind: "profile_link".to_string(),
            weight: 0.90,
            relation: "ключевой интерес".to_string(),
        },
        MemoryGraphEdge {
            source: PROFILE_NODE_ID.to_string(),
            target: "topic:muzyka-i-utro".to_string(),
            kind: "profile_link".to_string(),
            weight: 0.85,
            relation: "ежедневный ритуал".to_string(),
        },
        MemoryGraphEdge {
            source: "episode:jazz-bass-eq".to_string(),
            target: "topic:zvuk-i-dsp".to_string(),
            kind: "episode_link".to_string(),
            weight: 0.95,
            relation: "обсуждалась тема".to_string(),
        },
        MemoryGraphEdge {
            source: "episode:jazz-bass-eq".to_string(),
            target: "topic:muzyka-i-utro".to_string(),
            kind: "episode_link".to_string(),
            weight: 0.84,
            relation: "контекст прослушивания".to_string(),
        },
        MemoryGraphEdge {
            source: "episode:jazz-bass-eq".to_string(),
            target: "memory:camilladsp-60hz".to_string(),
            kind: "episode_link".to_string(),
            weight: 0.92,
            relation: "принято решение".to_string(),
        },
        MemoryGraphEdge {
            source: "memory:camilladsp-60hz".to_string(),
            target: "topic:zvuk-i-dsp".to_string(),
            kind: "weighted".to_string(),
            weight: 0.91,
            relation: "настройка акустики".to_string(),
        },
        MemoryGraphEdge {
            source: "memory:filter-coffee-jazz".to_string(),
            target: "topic:muzyka-i-utro".to_string(),
            kind: "weighted".to_string(),
            weight: 0.89,
            relation: "привычка владельца".to_string(),
        },
        MemoryGraphEdge {
            source: "topic:zvuk-i-dsp".to_string(),
            target: "topic:muzyka-i-utro".to_string(),
            kind: "semantic".to_string(),
            weight: 0.58,
            relation: "похожий смысл (68%)".to_string(),
        },
    ];

    MemoryGraphResponse {
        ok: true,
        vault_path: "qdrant://engram-qdrant:6333/engram_memory (demo)".to_string(),
        stats: MemoryGraphStats {
            notes: nodes.len(),
            links: edges.len(),
            tags: 7,
            history: 1,
            topics: 2,
            episodes: 1,
            facts: 2,
        },
        nodes,
        edges,
    }
}

pub fn demo_semantic_memory_note(id_or_path: &str) -> Result<MemoryNoteResponse, NoteReadError> {
    let key = id_or_path.trim();
    if key.contains("..") || key.starts_with('/') || key.contains('\\') {
        return Err(NoteReadError::InvalidPath("invalid demo path".to_string()));
    }
    let (id, group, title, tags, content) = match key {
        PROFILE_NODE_ID | "ENGRAM/Profile.md" | "ENGRAM/Profile" => (
            PROFILE_NODE_ID,
            "profile",
            "Профиль владельца",
            vec!["профиль".to_string(), "дом".to_string()],
            "**Важность GPT:** `100%`\n\n### Суть\nЛюбит чистый сбалансированный звук без гула на басах, по утрам слушает спокойный джаз под фильтр-кофе.\n\n### Взвешенные связи графа\n- [[topic:zvuk-i-dsp|Звук и акустика Станции]] — *ключевой интерес* (`вес 0.90`)\n- [[topic:muzyka-i-utro|Музыка и утренние ритуалы]] — *ежедневный ритуал* (`вес 0.85`)\n",
        ),
        "topic:zvuk-i-dsp" => (
            "topic:zvuk-i-dsp",
            "topic",
            "Звук и акустика Станции",
            vec!["звук".to_string(), "dsp".to_string()],
            "**Важность GPT:** `94%` · **Упоминаний:** `4`\n\n### Суть\nНастройка звучания Яндекс Станции 2 в комнате через CamillaDSP.\n\n### Веса смыслов (Qdrant Sparse)\n`акустика: 0.98` · `camilladsp: 0.95` · `бас: 0.90` · `эквализация: 0.88`\n\n### Взвешенные связи графа\n- [[episode:jazz-bass-eq|Беседа: гул баса на утреннем джазе]] — *обсуждалась тема* (`вес 0.95`)\n- [[memory:camilladsp-60hz|Фильтр резонанса 60 Гц]] — *настройка акустики* (`вес 0.91`)\n",
        ),
        "topic:muzyka-i-utro" => (
            "topic:muzyka-i-utro",
            "topic",
            "Музыка и утренние ритуалы",
            vec!["музыка".to_string(), "утро".to_string()],
            "**Важность GPT:** `88%` · **Упоминаний:** `3`\n\n### Суть\nУтренние музыкальные привычки владельца и атмосфера дома.\n\n### Веса смыслов (Qdrant Sparse)\n`джаз: 0.95` · `утро: 0.90` · `кофе: 0.82` · `плейлист: 0.78`\n",
        ),
        "episode:jazz-bass-eq" => (
            "episode:jazz-bass-eq",
            "episode",
            "Беседа: гул баса на утреннем джазе",
            vec!["звук".to_string(), "джаз".to_string()],
            "**Важность GPT:** `82%` · **Упоминаний:** `1`\n\n### Суть\nОбсудили гул контрабаса в углу комнаты во время утреннего плейлиста и скорректировали фильтр 60 Гц.\n\n### Содержание беседы\n**Пользователь:** На утреннем джазе контрабас чуть подгуживает в углу, давай приберём гул.\n\n**ENGRAM:** Ослабил пик 60 Гц на 4.5 дБ в профиле CamillaDSP — теперь контрабас звучит плотно и без гула.\n",
        ),
        "memory:camilladsp-60hz" => (
            "memory:camilladsp-60hz",
            "memory",
            "Фильтр резонанса 60 Гц",
            vec!["dsp".to_string(), "акустика".to_string()],
            "**Важность GPT:** `86%`\n\n### Суть\nВ комнате есть стоячая волна около 60 Гц; оптимальная коррекция — `-4.5 дБ` в CamillaDSP.\n",
        ),
        "memory:filter-coffee-jazz" => (
            "memory:filter-coffee-jazz",
            "memory",
            "Фильтр-кофе и спокойный джаз утром",
            vec!["привычки".to_string(), "утро".to_string()],
            "**Важность GPT:** `80%`\n\n### Суть\nОколо 08:30 утра предпочитает фильтр-кофе без сахара и спокойный инструментальный джаз на невысокой громкости.\n",
        ),
        _ => return Err(NoteReadError::NotFound),
    };

    Ok(MemoryNoteResponse {
        ok: true,
        path: id.to_string(),
        title: title.to_string(),
        group: group.to_string(),
        tags,
        updated_at: Some("2026-12-04T09:00:00Z".to_string()),
        content: content.to_string(),
    })
}
