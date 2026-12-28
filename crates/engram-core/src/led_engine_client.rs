use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};

const DEFAULT_SHORT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_PUT_EFFECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_EFFECT_SOURCE_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedEffectMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedEngineRuntime {
    pub version: u32,
    pub on: bool,
    pub effect: String,
    pub rgb: [f32; 3],
    pub led_speed: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedRuntimeResponse {
    pub version: u32,
    pub on: bool,
    pub effect: String,
    pub rgb: [f32; 3],
    pub led_speed: f64,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LedRuntimeUpdateRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rgb: Option<[f32; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub led_speed: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vars: Option<JsonMap<String, JsonValue>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedEffectCatalogEntry {
    pub id: String,
    pub builtin: bool,
    pub meta: LedEffectMeta,
    pub schema: BTreeMap<String, JsonValue>,
    pub vars: JsonMap<String, JsonValue>,
    pub has_override: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedCatalogResponse {
    pub runtime: LedEngineRuntime,
    #[serde(default)]
    pub last_error: Option<String>,
    pub effects: Vec<LedEffectCatalogEntry>,
}

impl LedCatalogResponse {
    pub fn effect_ids(&self) -> Vec<String> {
        self.effects.iter().map(|e| e.id.clone()).collect()
    }

    pub fn strip_sources(&mut self) {
        for entry in &mut self.effects {
            entry.source = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedEffectVarsResponse {
    pub id: String,
    pub vars: JsonMap<String, JsonValue>,
    pub has_override: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedDeleteEffectResponse {
    pub ok: bool,
    pub deleted: String,
    pub runtime: LedRuntimeResponse,
}

#[derive(Debug, thiserror::Error)]
pub enum LedEngineError {
    #[error("station led_engine is not configured (STATION_ROOM_CORRECTION_URL is empty)")]
    Unconfigured,
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    PayloadTooLarge(String),
    #[error("{0}")]
    Unavailable(String),
}

pub fn validate_effect_id(id: &str) -> Result<(), String> {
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

#[derive(Clone)]
pub struct LedEngineClient {
    base_url: Option<String>,
    client: reqwest::Client,
    put_client: reqwest::Client,
}

impl LedEngineClient {
    pub fn new(room_correction_url: &str) -> Self {
        let trimmed = room_correction_url.trim().trim_end_matches('/');
        let base_url = (!trimmed.is_empty()).then(|| trimmed.to_string());
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(1))
            .timeout(DEFAULT_SHORT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let put_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(1))
            .timeout(DEFAULT_PUT_EFFECT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url,
            client,
            put_client,
        }
    }

    pub fn is_configured(&self) -> bool {
        self.base_url.is_some()
    }

    fn base(&self) -> Result<&str, LedEngineError> {
        self.base_url
            .as_deref()
            .ok_or(LedEngineError::Unconfigured)
    }

    async fn parse_json<T: for<'de> Deserialize<'de>>(
        resp: reqwest::Response,
        not_found_is_unavailable: bool,
    ) -> Result<T, LedEngineError> {
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| LedEngineError::Unavailable(format!("failed reading led_engine response: {e}")))?;
        if status.is_success() {
            return serde_json::from_str::<T>(&text).map_err(|e| {
                LedEngineError::Unavailable(format!("invalid JSON from led_engine: {e}"))
            });
        }
        let msg = serde_json::from_str::<JsonValue>(&text)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
            .unwrap_or_else(|| format!("station led_engine returned HTTP {status}"));
        match status.as_u16() {
            400 => Err(LedEngineError::BadRequest(msg)),
            404 if not_found_is_unavailable => Err(LedEngineError::Unavailable(
                "station room-calibrator does not support /led/* endpoints".to_string(),
            )),
            404 => Err(LedEngineError::NotFound(msg)),
            409 => Err(LedEngineError::Conflict(msg)),
            413 => Err(LedEngineError::PayloadTooLarge(msg)),
            _ => Err(LedEngineError::Unavailable(msg)),
        }
    }

    pub async fn get_catalog(&self) -> Result<LedCatalogResponse, LedEngineError> {
        let url = format!("{}/led/catalog", self.base()?);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| LedEngineError::Unavailable(format!("led_engine unreachable: {e}")))?;
        Self::parse_json(resp, true).await
    }

    pub async fn update_runtime(
        &self,
        req: &LedRuntimeUpdateRequest,
    ) -> Result<LedRuntimeResponse, LedEngineError> {
        let url = format!("{}/led/runtime", self.base()?);
        let resp = self
            .client
            .post(&url)
            .json(req)
            .send()
            .await
            .map_err(|e| LedEngineError::Unavailable(format!("led_engine unreachable: {e}")))?;
        Self::parse_json(resp, true).await
    }

    pub async fn put_effect(
        &self,
        id: &str,
        source: &str,
    ) -> Result<LedEffectCatalogEntry, LedEngineError> {
        validate_effect_id(id).map_err(LedEngineError::BadRequest)?;
        if source.len() > MAX_EFFECT_SOURCE_BYTES {
            return Err(LedEngineError::BadRequest(format!(
                "script size ({} bytes) exceeds {} byte limit",
                source.len(),
                MAX_EFFECT_SOURCE_BYTES
            )));
        }
        let url = format!("{}/led/effects/{id}", self.base()?);
        let resp = self
            .put_client
            .put(&url)
            .json(&serde_json::json!({ "source": source }))
            .send()
            .await
            .map_err(|e| LedEngineError::Unavailable(format!("led_engine unreachable: {e}")))?;
        Self::parse_json(resp, false).await
    }

    pub async fn delete_effect(&self, id: &str) -> Result<LedDeleteEffectResponse, LedEngineError> {
        validate_effect_id(id).map_err(LedEngineError::BadRequest)?;
        let url = format!("{}/led/effects/{id}", self.base()?);
        let resp = self
            .client
            .delete(&url)
            .send()
            .await
            .map_err(|e| LedEngineError::Unavailable(format!("led_engine unreachable: {e}")))?;
        Self::parse_json(resp, false).await
    }

    pub async fn put_effect_vars(
        &self,
        id: &str,
        vars: &JsonMap<String, JsonValue>,
    ) -> Result<LedEffectVarsResponse, LedEngineError> {
        validate_effect_id(id).map_err(LedEngineError::BadRequest)?;
        let url = format!("{}/led/effects/{id}/vars", self.base()?);
        let resp = self
            .client
            .put(&url)
            .json(vars)
            .send()
            .await
            .map_err(|e| LedEngineError::Unavailable(format!("led_engine unreachable: {e}")))?;
        Self::parse_json(resp, false).await
    }

    pub async fn delete_effect_vars(&self, id: &str) -> Result<LedEffectVarsResponse, LedEngineError> {
        validate_effect_id(id).map_err(LedEngineError::BadRequest)?;
        let url = format!("{}/led/effects/{id}/vars", self.base()?);
        let resp = self
            .client
            .delete(&url)
            .send()
            .await
            .map_err(|e| LedEngineError::Unavailable(format!("led_engine unreachable: {e}")))?;
        Self::parse_json(resp, false).await
    }
}
