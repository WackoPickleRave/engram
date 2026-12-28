use crate::state::atomic_write;
use rquickjs::context::EvalOptions;
use rquickjs::{CaughtError, Context, Ctx, Function, Object, Persistent, Runtime, TypedArray, Value};
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use std::collections::BTreeMap;
use std::fs;
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_LED_UDP: &str = "127.0.0.1:16053";
pub const LED_COUNT: usize = 88;
pub const FRAME_FLOATS: usize = LED_COUNT * 3;
pub const UDP_PACKET_BYTES: usize = 4 + FRAME_FLOATS * 4;

const UDP_MAGIC: [u8; 2] = *b"EL";
const UDP_VERSION: u8 = 1;
const UDP_FLAGS: u8 = 0;

pub const MAX_SCRIPT_BYTES: usize = 32 * 1024;
pub const MAX_CUSTOM_EFFECTS: usize = 64;
pub const MAX_SCHEMA_FIELDS: usize = 12;

const JS_MEMORY_LIMIT: usize = 4 * 1024 * 1024;
const JS_STACK_LIMIT: usize = 256 * 1024;
const FRAME_TIMEOUT_US: u32 = 5_000;
const FRAME_INTERVAL: Duration = Duration::from_millis(20);
const MAX_CONSECUTIVE_ERRORS: u32 = 3;
const MIN_LED_SPEED: f64 = 0.25;
const MAX_LED_SPEED: f64 = 4.0;

const BUILTIN_EFFECTS: &[(&str, &str)] = &[
    ("None", include_str!("led_effects/none.js")),
    ("Radar", include_str!("led_effects/radar.js")),
    ("Ripple", include_str!("led_effects/ripple.js")),
    ("Rain", include_str!("led_effects/rain.js")),
    ("Matrix", include_str!("led_effects/matrix.js")),
    ("Plasma", include_str!("led_effects/plasma.js")),
    ("Waves", include_str!("led_effects/waves.js")),
    ("Spiral", include_str!("led_effects/spiral.js")),
    ("Heartbeat", include_str!("led_effects/heartbeat.js")),
    ("Candle", include_str!("led_effects/candle.js")),
    ("Fire", include_str!("led_effects/fire.js")),
];

// Evaluated once per QuickJS Context. Keeps internal engine buffers inside a closure
// so user scripts cannot corrupt them while running zero-FFI math helpers at 50 FPS.
const JS_BOOTSTRAP: &str = r#"
"use strict";
(() => {
  const TAU = Math.PI * 2;
  const PANEL_LEDS = 84;
  const CX = 7.0, CY = 6.0, HALF = 3.0, RAD = 2.0;
  const PERIMETER = 4.0 * HALF + TAU * RAD;

  const PANEL_XY = [
    [1,0],[3,0],[5,0],[7,0],[9,0],[11,0],[13,0],
    [0,1],[2,1],[4,1],[6,1],[8,1],[10,1],[12,1],[14,1],
    [1,2],[3,2],[5,2],[7,2],[9,2],[11,2],[13,2],
    [0,3],[2,3],[4,3],[6,3],[8,3],[10,3],[12,3],[14,3],
    [1,4],[3,4],[5,4],[7,4],[9,4],[11,4],[13,4],
    [0,5],[2,5],[12,5],[14,5],
    [1,6],[13,6],
    [0,7],[2,7],[12,7],[14,7],
    [1,8],[3,8],[5,8],[7,8],[9,8],[11,8],[13,8],
    [0,9],[2,9],[4,9],[6,9],[8,9],[10,9],[12,9],[14,9],
    [1,10],[3,10],[5,10],[7,10],[9,10],[11,10],[13,10],
    [0,11],[2,11],[4,11],[6,11],[8,11],[10,11],[12,11],[14,11],
    [1,12],[3,12],[5,12],[7,12],[9,12],[11,12],[13,12],
    [8,7],[6,7],[6,5],[8,5],
  ];

  function clamp01(v) {
    return v > 0 ? (v < 1 ? v : 1) : 0;
  }

  function smoothstep(e0, e1, x) {
    const t = clamp01((x - e0) / (e1 - e0));
    return t * t * (3.0 - 2.0 * t);
  }

  function hsv(h, s, v) {
    let hh = h % 1.0;
    if (hh < 0) hh += 1.0;
    const i = Math.floor(hh * 6.0);
    const f = hh * 6.0 - i;
    const p = v * (1.0 - s);
    const q = v * (1.0 - f * s);
    const t = v * (1.0 - (1.0 - f) * s);
    switch (i % 6) {
      case 0: return [v, t, p];
      case 1: return [q, v, p];
      case 2: return [p, v, t];
      case 3: return [p, q, v];
      case 4: return [t, p, v];
      default: return [v, p, q];
    }
  }

  function stock(rgbHex, k) {
    const kk = k > 0 ? k : 0;
    return [
      Math.sqrt((((rgbHex >> 16) & 0xff) / 255.0) * kk),
      Math.sqrt((((rgbHex >> 8) & 0xff) / 255.0) * kk),
      Math.sqrt(((rgbHex & 0xff) / 255.0) * kk),
    ];
  }

  function hash(n) {
    const s = Math.sin(n * 127.1 + 311.7) * 43758.5453123;
    return s - Math.floor(s);
  }

  function hash2(ix, iy) {
    const s = Math.sin(ix * 127.1 + iy * 311.7) * 43758.5453123;
    return s - Math.floor(s);
  }

  function noise2(x, y) {
    const ix = Math.floor(x);
    const iy = Math.floor(y);
    const fx = x - ix;
    const fy = y - iy;
    const u = fx * fx * (3.0 - 2.0 * fx);
    const v = fy * fy * (3.0 - 2.0 * fy);
    const a = hash2(ix, iy);
    const b = hash2(ix + 1, iy);
    const c = hash2(ix, iy + 1);
    const d = hash2(ix + 1, iy + 1);
    return a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v;
  }

  function mix(a, b, k) {
    if (typeof a === "number") return a + (b - a) * k;
    return [
      a[0] + (b[0] - a[0]) * k,
      a[1] + (b[1] - a[1]) * k,
      a[2] + (b[2] - a[2]) * k,
    ];
  }

  function set(out, i, r, g, b) {
    if (i >= 0 && i < 88) {
      const o = i * 3;
      out[o] = r;
      out[o + 1] = g;
      out[o + 2] = b;
    }
  }

  function paletteOut(pal, k, out, idx) {
    const n = pal ? pal.length : 0;
    if (n === 0 || idx < 0 || idx >= 88) return;
    const o = idx * 3;
    if (n === 1) {
      out[o] = pal[0][0];
      out[o + 1] = pal[0][1];
      out[o + 2] = pal[0][2];
      return;
    }
    const u = clamp01(k) * (n - 1);
    const seg = Math.min(n - 2, Math.floor(u));
    const f = u - seg;
    const c0 = pal[seg];
    const c1 = pal[seg + 1];
    out[o] = c0[0] + (c1[0] - c0[0]) * f;
    out[o + 1] = c0[1] + (c1[1] - c0[1]) * f;
    out[o + 2] = c0[2] + (c1[2] - c0[2]) * f;
  }

  function contourPos(dx, dy) {
    if (Math.abs(dx) <= HALF) {
      if (dy < 0) return dx >= 0 ? dx : PERIMETER + dx;
      return HALF + Math.PI * RAD + (HALF - dx);
    }
    if (dx > 0) {
      return HALF + RAD * (Math.atan2(dy, dx - HALF) + Math.PI / 2.0);
    }
    let ph = Math.atan2(dy, dx + HALF);
    if (ph < Math.PI / 2.0) ph += TAU;
    return 3.0 * HALF + Math.PI * RAD + RAD * (ph - Math.PI / 2.0);
  }

  const LEDS = Object.freeze(PANEL_XY.map(([col, row], i) => {
    const nx = (col - 7.0) / 7.0;
    const ny = (row - 6.0) / 6.0;
    const r = Math.hypot(nx, ny);
    const angle = Math.atan2(ny, nx);
    const dx = col - CX;
    const dy = row - CY;
    const sx = Math.max(Math.abs(dx) - HALF, 0.0);
    const sd = Math.hypot(sx, dy) - RAD;
    const s = contourPos(dx, dy) / PERIMETER;
    const contour = i < PANEL_LEDS ? 1.0 - smoothstep(0.45, 0.95, Math.abs(sd)) : 0.0;
    const halo = i < PANEL_LEDS && sd > 0.6 ? 1.0 - smoothstep(0.75, 2.4, sd) : 0.0;
    return Object.freeze({
      i, col, row, nx, ny, r, angle, s, contour, halo,
      isLogo: i >= PANEL_LEDS,
    });
  }));

  const out = new Float32Array(264);
  const prev = new Float32Array(264);
  const ctx = {
    t: 0,
    dt: 0,
    frame: 0,
    speed: 1,
    rgb: [1, 1, 1],
    prev,
    set,
    mix,
    clamp01,
    smoothstep,
    hsv,
    stock,
    hash,
    noise2,
    paletteOut,
  };

  let effect = null;
  let vars = {};
  let state = {};

  return {
    out,
    setEffect(obj, jsVars) {
      if (!obj || typeof obj !== "object" || typeof obj.render !== "function") {
        throw new TypeError("effect must evaluate to an object with a render(ctx, vars, state, LEDS, out) function");
      }
      if (obj.setup !== undefined && typeof obj.setup !== "function") {
        throw new TypeError("effect.setup must be a function when provided");
      }
      prev.fill(0);
      out.fill(0);
      vars = jsVars || {};
      state = obj.setup ? (obj.setup(LEDS) ?? {}) : {};
      effect = obj;
    },
    setVars(jsVars) {
      vars = jsVars || {};
    },
    step(t, dt, frame, speed, r, g, b) {
      ctx.t = t;
      ctx.dt = dt;
      ctx.frame = frame;
      ctx.speed = speed;
      ctx.rgb[0] = r;
      ctx.rgb[1] = g;
      ctx.rgb[2] = b;
      out.fill(0);
      effect.render(ctx, vars, state, LEDS, out);
      prev.set(out);
    },
  };
})()
"#;

#[derive(Debug, Clone)]
pub enum LedError {
    BadRequest(String),
    NotFound(String),
    Conflict(String),
    Internal(String),
}

impl std::fmt::Display for LedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LedError::BadRequest(m)
            | LedError::NotFound(m)
            | LedError::Conflict(m)
            | LedError::Internal(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for LedError {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SchemaField {
    Color {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        default: String,
    },
    Palette {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        default: Vec<String>,
    },
    Number {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        min: f64,
        max: f64,
        step: f64,
        default: f64,
    },
    Boolean {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        default: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EffectMeta {
    pub name: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LedRuntime {
    pub version: u32,
    pub on: bool,
    pub effect: String,
    pub rgb: [f32; 3],
    pub led_speed: f64,
}

impl Default for LedRuntime {
    fn default() -> Self {
        Self {
            version: 1,
            on: false,
            effect: "None".to_string(),
            rgb: [1.0, 1.0, 1.0],
            led_speed: 1.0,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeResponse {
    pub version: u32,
    pub on: bool,
    pub effect: String,
    pub rgb: [f32; 3],
    pub led_speed: f64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeUpdateRequest {
    pub on: Option<bool>,
    pub effect: Option<String>,
    pub rgb: Option<[f32; 3]>,
    pub led_speed: Option<f64>,
    pub vars: Option<JsonMap<String, JsonValue>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EffectCatalogEntry {
    pub id: String,
    pub builtin: bool,
    pub meta: EffectMeta,
    pub schema: BTreeMap<String, SchemaField>,
    pub vars: JsonMap<String, JsonValue>,
    pub has_override: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CatalogResponse {
    pub runtime: LedRuntime,
    pub last_error: Option<String>,
    pub effects: Vec<EffectCatalogEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EffectVarsResponse {
    pub id: String,
    pub vars: JsonMap<String, JsonValue>,
    pub has_override: bool,
}

#[derive(Debug, Clone)]
struct EffectRecord {
    id: String,
    builtin: bool,
    meta: EffectMeta,
    schema: BTreeMap<String, SchemaField>,
    overrides: JsonMap<String, JsonValue>,
    source: String,
}

impl EffectRecord {
    fn effective_vars(&self) -> JsonMap<String, JsonValue> {
        let mut out = JsonMap::new();
        for (k, field) in &self.schema {
            let val = self
                .overrides
                .get(k)
                .cloned()
                .unwrap_or_else(|| schema_default_json(field));
            out.insert(k.clone(), val);
        }
        out
    }

    fn to_catalog_entry(&self) -> EffectCatalogEntry {
        EffectCatalogEntry {
            id: self.id.clone(),
            builtin: self.builtin,
            meta: self.meta.clone(),
            schema: self.schema.clone(),
            vars: self.effective_vars(),
            has_override: !self.overrides.is_empty(),
            source: self.source.clone(),
        }
    }
}

pub fn validate_effect_id(id: &str) -> Result<(), LedError> {
    if id.is_empty() || id.len() > 32 {
        return Err(LedError::BadRequest(
            "effect id must be 1..=32 ASCII characters ([A-Za-z0-9_-])".to_string(),
        ));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(LedError::BadRequest(
            "effect id may only contain [A-Za-z0-9_-]".to_string(),
        ));
    }
    Ok(())
}

fn is_valid_schema_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn parse_hex_color(s: &str) -> Option<[f64; 3]> {
    let bytes = s.as_bytes();
    if bytes.len() != 7 || bytes[0] != b'#' {
        return None;
    }
    let hex_byte = |hi: u8, lo: u8| -> Option<u8> {
        let h = (hi as char).to_digit(16)?;
        let l = (lo as char).to_digit(16)?;
        Some(((h << 4) | l) as u8)
    };
    let r = hex_byte(bytes[1], bytes[2])? as f64 / 255.0;
    let g = hex_byte(bytes[3], bytes[4])? as f64 / 255.0;
    let b = hex_byte(bytes[5], bytes[6])? as f64 / 255.0;
    Some([r, g, b])
}

fn schema_default_json(field: &SchemaField) -> JsonValue {
    match field {
        SchemaField::Color { default, .. } => JsonValue::String(default.clone()),
        SchemaField::Palette { default, .. } => JsonValue::Array(
            default
                .iter()
                .map(|c| JsonValue::String(c.clone()))
                .collect(),
        ),
        SchemaField::Number { default, .. } => serde_json::json!(*default),
        SchemaField::Boolean { default, .. } => JsonValue::Bool(*default),
    }
}

fn validate_schema(schema: &BTreeMap<String, SchemaField>) -> Result<(), LedError> {
    if schema.len() > MAX_SCHEMA_FIELDS {
        return Err(LedError::BadRequest(format!(
            "schema may define at most {MAX_SCHEMA_FIELDS} controls"
        )));
    }
    for (k, field) in schema {
        if !is_valid_schema_key(k) {
            return Err(LedError::BadRequest(format!(
                "invalid schema key '{k}': expected [A-Za-z_][A-Za-z0-9_]{{0,31}}"
            )));
        }
        match field {
            SchemaField::Color { default, .. } => {
                if parse_hex_color(default).is_none() {
                    return Err(LedError::BadRequest(format!(
                        "schema '{k}': color default must be #RRGGBB"
                    )));
                }
            }
            SchemaField::Palette { default, .. } => {
                if !(2..=4).contains(&default.len()) {
                    return Err(LedError::BadRequest(format!(
                        "schema '{k}': palette default must contain 2..=4 #RRGGBB colors"
                    )));
                }
                for c in default {
                    if parse_hex_color(c).is_none() {
                        return Err(LedError::BadRequest(format!(
                            "schema '{k}': invalid palette color '{c}', expected #RRGGBB"
                        )));
                    }
                }
            }
            SchemaField::Number {
                min,
                max,
                step,
                default,
                ..
            } => {
                if !min.is_finite() || !max.is_finite() || !step.is_finite() || !default.is_finite()
                {
                    return Err(LedError::BadRequest(format!(
                        "schema '{k}': number min/max/step/default must be finite"
                    )));
                }
                if min > max {
                    return Err(LedError::BadRequest(format!(
                        "schema '{k}': number min ({min}) > max ({max})"
                    )));
                }
                if *step <= 0.0 {
                    return Err(LedError::BadRequest(format!(
                        "schema '{k}': number step must be > 0"
                    )));
                }
                if default < min || default > max {
                    return Err(LedError::BadRequest(format!(
                        "schema '{k}': number default ({default}) outside [{min}, {max}]"
                    )));
                }
            }
            SchemaField::Boolean { .. } => {}
        }
    }
    Ok(())
}

fn validate_var_value(key: &str, field: &SchemaField, val: &JsonValue) -> Result<JsonValue, LedError> {
    match field {
        SchemaField::Color { .. } => {
            let s = val.as_str().ok_or_else(|| {
                LedError::BadRequest(format!("var '{key}' must be a #RRGGBB string"))
            })?;
            if parse_hex_color(s).is_none() {
                return Err(LedError::BadRequest(format!(
                    "var '{key}' must be a #RRGGBB hex color"
                )));
            }
            Ok(JsonValue::String(s.to_ascii_lowercase()))
        }
        SchemaField::Palette { .. } => {
            let arr = val.as_array().ok_or_else(|| {
                LedError::BadRequest(format!(
                    "var '{key}' must be an array of 2..=4 #RRGGBB colors"
                ))
            })?;
            if !(2..=4).contains(&arr.len()) {
                return Err(LedError::BadRequest(format!(
                    "var '{key}' palette must contain 2..=4 colors"
                )));
            }
            let mut normalized = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    LedError::BadRequest(format!("var '{key}' palette entries must be strings"))
                })?;
                if parse_hex_color(s).is_none() {
                    return Err(LedError::BadRequest(format!(
                        "var '{key}' invalid palette color '{s}'"
                    )));
                }
                normalized.push(JsonValue::String(s.to_ascii_lowercase()));
            }
            Ok(JsonValue::Array(normalized))
        }
        SchemaField::Number { min, max, .. } => {
            let n = val.as_f64().ok_or_else(|| {
                LedError::BadRequest(format!("var '{key}' must be a finite number"))
            })?;
            if !n.is_finite() || n < *min || n > *max {
                return Err(LedError::BadRequest(format!(
                    "var '{key}' ({n}) must be within [{min}, {max}]"
                )));
            }
            Ok(serde_json::json!(n))
        }
        SchemaField::Boolean { .. } => {
            let b = val.as_bool().ok_or_else(|| {
                LedError::BadRequest(format!("var '{key}' must be a boolean"))
            })?;
            Ok(JsonValue::Bool(b))
        }
    }
}

fn validate_vars_patch(
    schema: &BTreeMap<String, SchemaField>,
    patch: &JsonMap<String, JsonValue>,
) -> Result<JsonMap<String, JsonValue>, LedError> {
    let mut cleaned = JsonMap::new();
    for (k, v) in patch {
        let Some(field) = schema.get(k) else {
            return Err(LedError::BadRequest(format!(
                "unknown variable '{k}' (not in effect schema)"
            )));
        };
        cleaned.insert(k.clone(), validate_var_value(k, field, v)?);
    }
    Ok(cleaned)
}

/// Convert JSON schema vars (`#RRGGBB`, palettes) into pre-parsed float arrays once on load/change.
fn vars_to_js_json(
    schema: &BTreeMap<String, SchemaField>,
    effective: &JsonMap<String, JsonValue>,
) -> String {
    let mut js_map = JsonMap::new();
    for (k, field) in schema {
        let raw = effective
            .get(k)
            .cloned()
            .unwrap_or_else(|| schema_default_json(field));
        let converted = match field {
            SchemaField::Color { default, .. } => {
                let rgb = raw
                    .as_str()
                    .and_then(parse_hex_color)
                    .or_else(|| parse_hex_color(default))
                    .unwrap_or([1.0, 1.0, 1.0]);
                serde_json::json!(rgb)
            }
            SchemaField::Palette { default, .. } => {
                let stops: Vec<[f64; 3]> = raw
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().and_then(parse_hex_color))
                            .collect()
                    })
                    .filter(|v: &Vec<[f64; 3]>| !v.is_empty())
                    .unwrap_or_else(|| {
                        default
                            .iter()
                            .filter_map(|s| parse_hex_color(s))
                            .collect()
                    });
                serde_json::json!(stops)
            }
            SchemaField::Number {
                min, max, default, ..
            } => {
                let n = raw
                    .as_f64()
                    .filter(|v| v.is_finite())
                    .unwrap_or(*default)
                    .clamp(*min, *max);
                serde_json::json!(n)
            }
            SchemaField::Boolean { default, .. } => {
                JsonValue::Bool(raw.as_bool().unwrap_or(*default))
            }
        };
        js_map.insert(k.clone(), converted);
    }
    JsonValue::Object(js_map).to_string()
}

/// Pack 264 floats into the exact 1060-byte Phase 1 UDP packet (`EL\x01\x00` + 264 LE f32).
pub fn pack_udp_frame(floats: &[f32; FRAME_FLOATS], dst: &mut [u8; UDP_PACKET_BYTES]) {
    dst[0] = UDP_MAGIC[0];
    dst[1] = UDP_MAGIC[1];
    dst[2] = UDP_VERSION;
    dst[3] = UDP_FLAGS;
    for (i, &raw) in floats.iter().enumerate() {
        let v = if raw.is_finite() {
            raw.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let off = 4 + i * 4;
        dst[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
}

/// Single-threaded sandboxed QuickJS-NG VM for dry-run validation and live 50 FPS rendering.
struct SandboxVm {
    // Drop order matters: Persistent -> Context -> Runtime so JS_FreeRuntime sees 0 live GC objects.
    harness: Persistent<Object<'static>>,
    ctx: Context,
    _rt: Runtime,
    epoch: Instant,
    deadline_us: Arc<AtomicU32>,
}

struct DeadlineGuard<'a>(&'a AtomicU32);

impl Drop for DeadlineGuard<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

impl SandboxVm {
    fn new() -> Result<Self, LedError> {
        let rt = Runtime::new()
            .map_err(|e| LedError::Internal(format!("quickjs runtime init failed: {e}")))?;
        rt.set_memory_limit(JS_MEMORY_LIMIT);
        rt.set_max_stack_size(JS_STACK_LIMIT);

        let epoch = Instant::now();
        let deadline_us = Arc::new(AtomicU32::new(0));
        let dl_clone = Arc::clone(&deadline_us);
        rt.set_interrupt_handler(Some(Box::new(move || {
            let dl = dl_clone.load(Ordering::Relaxed);
            if dl == 0 {
                return false;
            }
            let now = epoch.elapsed().as_micros() as u32;
            (now.wrapping_sub(dl) as i32) >= 0
        })));

        let ctx = Context::full(&rt)
            .map_err(|e| LedError::Internal(format!("quickjs context init failed: {e}")))?;

        let harness = ctx.with(|ctx| -> Result<Persistent<Object<'static>>, LedError> {
            let obj: Object = ctx
                .eval(JS_BOOTSTRAP)
                .map_err(|e| LedError::Internal(format_js_error(&ctx, e)))?;
            Ok(Persistent::save(&ctx, obj))
        })?;

        Ok(Self {
            _rt: rt,
            ctx,
            harness,
            epoch,
            deadline_us,
        })
    }

    fn arm_deadline(&self, timeout_us: u32) -> DeadlineGuard<'_> {
        let now = self.epoch.elapsed().as_micros() as u32;
        let mut dl = now.wrapping_add(timeout_us);
        if dl == 0 {
            dl = 1;
        }
        self.deadline_us.store(dl, Ordering::Relaxed);
        DeadlineGuard(&self.deadline_us)
    }

    fn load_effect(
        &self,
        id: &str,
        source: &str,
        vars_json: Option<&str>,
    ) -> Result<(EffectMeta, BTreeMap<String, SchemaField>), LedError> {
        self.ctx.with(|ctx| {
            // Keep the 5 ms interrupt deadline armed across eval, meta/schema extraction
            // (which triggers JS getters / toJSON), json_parse, and setup().
            let _dl = self.arm_deadline(FRAME_TIMEOUT_US);

            let wrapped = wrap_effect_source(source);
            let mut opts = EvalOptions::default();
            opts.global = true;
            opts.strict = true;
            opts.filename = Some(format!("{id}.js"));

            let effect_val: Value = ctx
                .eval_with_options(wrapped, opts)
                .map_err(|e| LedError::BadRequest(format_js_error(&ctx, e)))?;

            let effect_obj = effect_val.into_object().ok_or_else(|| {
                LedError::BadRequest("effect script must evaluate to an object".to_string())
            })?;

            let (meta, schema) = extract_meta_and_schema(&ctx, id, &effect_obj)?;
            let js_vars_str = match vars_json {
                Some(s) => s.to_string(),
                None => vars_to_js_json(&schema, &JsonMap::new()),
            };
            let js_vars: Value = ctx
                .json_parse(js_vars_str)
                .map_err(|e| LedError::Internal(format_js_error(&ctx, e)))?;

            let harness = self
                .harness
                .clone()
                .restore(&ctx)
                .map_err(|e| LedError::Internal(format!("harness restore failed: {e}")))?;
            let set_effect: Function = harness
                .get("setEffect")
                .map_err(|e| LedError::Internal(format_js_error(&ctx, e)))?;

            set_effect
                .call::<_, ()>((effect_obj, js_vars))
                .map_err(|e| LedError::BadRequest(format_js_error(&ctx, e)))?;

            Ok((meta, schema))
        })
    }

    fn set_vars(&self, vars_json: &str) -> Result<(), LedError> {
        self.ctx.with(|ctx| {
            let _dl = self.arm_deadline(FRAME_TIMEOUT_US);
            let js_vars: Value = ctx
                .json_parse(vars_json)
                .map_err(|e| LedError::Internal(format_js_error(&ctx, e)))?;
            let harness = self
                .harness
                .clone()
                .restore(&ctx)
                .map_err(|e| LedError::Internal(format!("harness restore failed: {e}")))?;
            let set_vars: Function = harness
                .get("setVars")
                .map_err(|e| LedError::Internal(format_js_error(&ctx, e)))?;
            set_vars
                .call::<_, ()>((js_vars,))
                .map_err(|e| LedError::Internal(format_js_error(&ctx, e)))
        })
    }

    fn render_frame(
        &self,
        t: f64,
        dt: f64,
        frame: u32,
        speed: f64,
        rgb: [f32; 3],
        require_finite: bool,
    ) -> Result<[f32; FRAME_FLOATS], LedError> {
        self.ctx.with(|ctx| {
            let _dl = self.arm_deadline(FRAME_TIMEOUT_US);
            let harness = self
                .harness
                .clone()
                .restore(&ctx)
                .map_err(|e| LedError::Internal(format!("harness restore failed: {e}")))?;
            let step: Function = harness
                .get("step")
                .map_err(|e| LedError::Internal(format_js_error(&ctx, e)))?;

            step.call::<_, ()>((
                t,
                dt,
                frame,
                speed,
                rgb[0] as f64,
                rgb[1] as f64,
                rgb[2] as f64,
            ))
            .map_err(|e| LedError::BadRequest(format_js_error(&ctx, e)))?;

            let out_ta: TypedArray<f32> = harness
                .get("out")
                .map_err(|e| LedError::Internal(format_js_error(&ctx, e)))?;
            let mut floats = [0.0f32; FRAME_FLOATS];
            // SAFETY: No JavaScript executes while the borrowed byte slice is read.
            let bytes = unsafe { out_ta.as_bytes() }.ok_or_else(|| {
                LedError::BadRequest("output Float32Array was detached by script".to_string())
            })?;
            if bytes.len() != FRAME_FLOATS * 4 {
                return Err(LedError::BadRequest(format!(
                    "unexpected output buffer length: {} bytes",
                    bytes.len()
                )));
            }
            for (i, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
                let v = f32::from_ne_bytes(*chunk);
                if require_finite && !v.is_finite() {
                    return Err(LedError::BadRequest(format!(
                        "non-finite output at LED {} channel {}",
                        i / 3,
                        i % 3
                    )));
                }
                floats[i] = v;
            }
            Ok(floats)
        })
    }
}

fn wrap_effect_source(source: &str) -> String {
    // Keep line 1 of user source on line 1 so syntax/runtime stack traces report accurate lines.
    format!("({source}\n)")
}

fn format_js_error(ctx: &Ctx<'_>, err: rquickjs::Error) -> String {
    match CaughtError::from_error(ctx, err) {
        CaughtError::Exception(exc) => {
            let name = exc
                .get::<_, Option<String>>("name")
                .ok()
                .flatten()
                .unwrap_or_else(|| "Error".to_string());
            let msg = exc.message().unwrap_or_else(|| exc.to_string());
            let line = exc.get::<_, Option<i32>>("lineNumber").ok().flatten();
            let col = exc.get::<_, Option<i32>>("columnNumber").ok().flatten();
            let loc = match (line, col) {
                (Some(l), Some(c)) => format!(" (line {l}:{c})"),
                (Some(l), None) => format!(" (line {l})"),
                _ => String::new(),
            };
            let stack_first = exc
                .stack()
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|l| format!(" [{l}]"))
                .unwrap_or_default();
            if msg.contains("interrupted") {
                format!("execution timeout (>{}ms limit){loc}{stack_first}", FRAME_TIMEOUT_US / 1000)
            } else {
                format!("{name}: {msg}{loc}{stack_first}")
            }
        }
        CaughtError::Value(val) => format!("JS threw non-Error value: {val:?}"),
        CaughtError::Error(e) => format!("JS engine error: {e}"),
    }
}

fn extract_meta_and_schema<'js>(
    ctx: &Ctx<'js>,
    id: &str,
    effect_obj: &Object<'js>,
) -> Result<(EffectMeta, BTreeMap<String, SchemaField>), LedError> {
    let render_val: Value = effect_obj
        .get("render")
        .map_err(|e| LedError::BadRequest(format_js_error(ctx, e)))?;
    if !render_val.is_function() {
        return Err(LedError::BadRequest(
            "effect must export a render(ctx, vars, state, LEDS, out) function".to_string(),
        ));
    }

    let meta_val: Value = effect_obj
        .get("meta")
        .map_err(|e| LedError::BadRequest(format_js_error(ctx, e)))?;
    let meta = if meta_val.is_undefined() || meta_val.is_null() {
        EffectMeta {
            name: id.to_string(),
            description: String::new(),
        }
    } else {
        let json_str = ctx
            .json_stringify(meta_val)
            .map_err(|e| LedError::BadRequest(format!("invalid meta: {}", format_js_error(ctx, e))))?
            .ok_or_else(|| LedError::BadRequest("effect.meta must be JSON-serializable".to_string()))?;
        let raw_meta: JsonValue = serde_json::from_str(&json_str.to_string().unwrap_or_default())
            .map_err(|e| LedError::BadRequest(format!("invalid meta JSON: {e}")))?;
        let obj = raw_meta
            .as_object()
            .ok_or_else(|| LedError::BadRequest("effect.meta must be an object".to_string()))?;
        let name = match obj.get("name") {
            Some(JsonValue::String(s)) if !s.trim().is_empty() => s.clone(),
            None => id.to_string(),
            _ => return Err(LedError::BadRequest("effect.meta.name must be a non-empty string".to_string())),
        };
        let description = match obj.get("description") {
            Some(JsonValue::String(s)) => s.clone(),
            None => String::new(),
            _ => return Err(LedError::BadRequest("effect.meta.description must be a string".to_string())),
        };
        EffectMeta { name, description }
    };

    let schema_val: Value = effect_obj
        .get("schema")
        .map_err(|e| LedError::BadRequest(format_js_error(ctx, e)))?;
    let schema: BTreeMap<String, SchemaField> = if schema_val.is_undefined() || schema_val.is_null() {
        BTreeMap::new()
    } else {
        let json_str = ctx
            .json_stringify(schema_val)
            .map_err(|e| LedError::BadRequest(format!("invalid schema: {}", format_js_error(ctx, e))))?
            .ok_or_else(|| LedError::BadRequest("effect.schema must be JSON-serializable".to_string()))?;
        let parsed: BTreeMap<String, SchemaField> =
            serde_json::from_str(&json_str.to_string().unwrap_or_default())
                .map_err(|e| LedError::BadRequest(format!("invalid effect.schema: {e}")))?;
        validate_schema(&parsed)?;
        parsed
    };

    Ok((meta, schema))
}

/// Compile in a fresh staging sandbox, validate schema, run `setup` + 2 dry-run frames (`t=0.0`, `t=0.5`).
pub fn dry_run_validate_script(
    id: &str,
    source: &str,
) -> Result<(EffectMeta, BTreeMap<String, SchemaField>), LedError> {
    if source.len() > MAX_SCRIPT_BYTES {
        return Err(LedError::BadRequest(format!(
            "script size ({} bytes) exceeds {} byte limit",
            source.len(),
            MAX_SCRIPT_BYTES
        )));
    }
    let vm = SandboxVm::new()?;
    let (meta, schema) = vm.load_effect(id, source, None)?;
    vm.render_frame(0.0, 0.0, 0, 1.0, [1.0, 1.0, 1.0], true)?;
    vm.render_frame(0.5, 0.02, 1, 1.0, [1.0, 1.0, 1.0], true)?;
    Ok((meta, schema))
}

struct EngineState {
    runtime: LedRuntime,
    effects: BTreeMap<String, EffectRecord>,
    last_error: Option<String>,
    effect_reload_gen: u64,
    vars_reload_gen: u64,
    shutdown: bool,
}

struct LedEngineInner {
    led_dir: PathBuf,
    udp_target: String,
    state: Mutex<EngineState>,
    cv: Condvar,
}

#[derive(Clone)]
pub struct LedEngine {
    inner: Arc<LedEngineInner>,
}

impl LedEngine {
    pub fn start(led_dir: PathBuf, udp_target: String) -> Result<Self, LedError> {
        let mut effects = BTreeMap::new();

        // 1. Load built-in effects (validate once at startup using a single staging VM).
        let staging = SandboxVm::new()?;
        for &(id, source) in BUILTIN_EFFECTS {
            let (meta, schema) = staging.load_effect(id, source, None)?;
            effects.insert(
                id.to_string(),
                EffectRecord {
                    id: id.to_string(),
                    builtin: true,
                    meta,
                    schema,
                    overrides: JsonMap::new(),
                    source: source.to_string(),
                },
            );
        }

        // 2. Load persisted custom scripts from <led_dir>/effects/*.js.
        let custom_dir = led_dir.join("effects");
        if let Ok(entries) = fs::read_dir(&custom_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("js") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if validate_effect_id(stem).is_err() || effects.contains_key(stem) {
                    continue;
                }
                let Ok(source) = fs::read_to_string(&path) else {
                    continue;
                };
                if let Ok((meta, schema)) = dry_run_validate_script(stem, &source) {
                    effects.insert(
                        stem.to_string(),
                        EffectRecord {
                            id: stem.to_string(),
                            builtin: false,
                            meta,
                            schema,
                            overrides: JsonMap::new(),
                            source,
                        },
                    );
                }
            }
        }

        // 3. Load persisted vars overrides from <led_dir>/overrides/*.json.
        let overrides_dir = led_dir.join("overrides");
        for rec in effects.values_mut() {
            let ov_path = overrides_dir.join(format!("{}.json", rec.id));
            if let Ok(raw) = fs::read_to_string(&ov_path) {
                if let Ok(map) = serde_json::from_str::<JsonMap<String, JsonValue>>(&raw) {
                    for (k, v) in map {
                        if let Some(field) = rec.schema.get(&k) {
                            if let Ok(valid) = validate_var_value(&k, field, &v) {
                                rec.overrides.insert(k, valid);
                            }
                        }
                    }
                }
            }
        }

        // 4. Load persisted runtime.json (fall back to defaults on missing/corrupt).
        let mut runtime = load_runtime(&led_dir).unwrap_or_default();
        if !effects.contains_key(&runtime.effect) {
            runtime.effect = "None".to_string();
        }
        runtime.led_speed = if runtime.led_speed.is_finite() {
            runtime.led_speed.clamp(MIN_LED_SPEED, MAX_LED_SPEED)
        } else {
            1.0
        };
        for c in &mut runtime.rgb {
            *c = if c.is_finite() { c.clamp(0.0, 1.0) } else { 1.0 };
        }

        let inner = Arc::new(LedEngineInner {
            led_dir,
            udp_target,
            state: Mutex::new(EngineState {
                runtime,
                effects,
                last_error: None,
                effect_reload_gen: 1,
                vars_reload_gen: 1,
                shutdown: false,
            }),
            cv: Condvar::new(),
        });

        let bg = Arc::clone(&inner);
        thread::Builder::new()
            .name("led-engine".to_string())
            .spawn(move || render_loop(bg))
            .map_err(|e| LedError::Internal(format!("failed to spawn led-engine thread: {e}")))?;

        Ok(Self { inner })
    }

    #[cfg(test)]
    pub fn shutdown(&self) {
        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        g.shutdown = true;
        self.inner.cv.notify_all();
    }

    pub fn get_runtime(&self) -> RuntimeResponse {
        let g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        RuntimeResponse {
            version: g.runtime.version,
            on: g.runtime.on,
            effect: g.runtime.effect.clone(),
            rgb: g.runtime.rgb,
            led_speed: g.runtime.led_speed,
            last_error: g.last_error.clone(),
        }
    }

    pub fn get_catalog(&self) -> CatalogResponse {
        let g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut list = Vec::with_capacity(g.effects.len());
        // Built-ins first in canonical order, then custom effects alphabetically.
        for &(id, _) in BUILTIN_EFFECTS {
            if let Some(rec) = g.effects.get(id) {
                list.push(rec.to_catalog_entry());
            }
        }
        for rec in g.effects.values() {
            if !rec.builtin {
                list.push(rec.to_catalog_entry());
            }
        }
        CatalogResponse {
            runtime: g.runtime.clone(),
            last_error: g.last_error.clone(),
            effects: list,
        }
    }

    pub fn update_runtime(&self, req: RuntimeUpdateRequest) -> Result<RuntimeResponse, LedError> {
        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());

        let target_effect = req
            .effect
            .as_deref()
            .unwrap_or(&g.runtime.effect)
            .to_string();
        if !g.effects.contains_key(&target_effect) {
            return Err(LedError::BadRequest(format!(
                "unknown effect '{target_effect}'"
            )));
        }

        if let Some(rgb) = req.rgb {
            for c in rgb {
                if !c.is_finite() || !(0.0..=1.0).contains(&c) {
                    return Err(LedError::BadRequest(
                        "rgb values must be finite numbers in 0.0..=1.0".to_string(),
                    ));
                }
            }
        }

        if let Some(speed) = req.led_speed {
            if !speed.is_finite() || !(MIN_LED_SPEED..=MAX_LED_SPEED).contains(&speed) {
                return Err(LedError::BadRequest(format!(
                    "led_speed must be in {MIN_LED_SPEED}..={MAX_LED_SPEED}"
                )));
            }
        }

        // Validate optional vars patch before mutating anything.
        let validated_vars = if let Some(ref patch) = req.vars {
            let schema = &g.effects[&target_effect].schema;
            Some(validate_vars_patch(schema, patch)?)
        } else {
            None
        };

        let effect_changed = target_effect != g.runtime.effect;
        let turning_on = req.on == Some(true) && !g.runtime.on;

        let mut next_runtime = g.runtime.clone();
        if let Some(on) = req.on {
            next_runtime.on = on;
        }
        next_runtime.effect = target_effect.clone();
        if let Some(rgb) = req.rgb {
            next_runtime.rgb = rgb;
        }
        if let Some(speed) = req.led_speed {
            next_runtime.led_speed = speed;
        }

        save_runtime(&self.inner.led_dir, &next_runtime)?;

        if let Some(clean_vars) = validated_vars {
            let rec = g.effects.get_mut(&target_effect).unwrap();
            let mut merged = rec.overrides.clone();
            for (k, v) in clean_vars {
                merged.insert(k, v);
            }
            save_overrides(&self.inner.led_dir, &target_effect, &merged)?;
            rec.overrides = merged;
            g.vars_reload_gen = g.vars_reload_gen.wrapping_add(1);
        }

        g.runtime = next_runtime;
        if effect_changed || turning_on {
            g.last_error = None;
        }
        if effect_changed {
            g.effect_reload_gen = g.effect_reload_gen.wrapping_add(1);
        }
        self.inner.cv.notify_all();

        Ok(RuntimeResponse {
            version: g.runtime.version,
            on: g.runtime.on,
            effect: g.runtime.effect.clone(),
            rgb: g.runtime.rgb,
            led_speed: g.runtime.led_speed,
            last_error: g.last_error.clone(),
        })
    }

    pub fn put_custom_effect(
        &self,
        id: &str,
        source: String,
    ) -> Result<EffectCatalogEntry, LedError> {
        validate_effect_id(id)?;
        if is_builtin_id(id) {
            return Err(LedError::Conflict(format!(
                "cannot overwrite built-in effect '{id}'; customize parameters via /led/effects/{id}/vars"
            )));
        }
        if source.len() > MAX_SCRIPT_BYTES {
            return Err(LedError::BadRequest(format!(
                "script size ({} bytes) exceeds {} byte limit",
                source.len(),
                MAX_SCRIPT_BYTES
            )));
        }

        // Check custom effect count limit before compiling.
        {
            let g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let is_update = g.effects.contains_key(id);
            let custom_count = g.effects.values().filter(|r| !r.builtin).count();
            if !is_update && custom_count >= MAX_CUSTOM_EFFECTS {
                return Err(LedError::BadRequest(format!(
                    "custom effect limit ({MAX_CUSTOM_EFFECTS}) reached"
                )));
            }
        }

        // Dry-run compile + setup + 2 frames in isolated staging VM (outside state lock).
        let (meta, schema) = dry_run_validate_script(id, &source)?;

        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let is_update = g.effects.contains_key(id);
        let custom_count = g.effects.values().filter(|r| !r.builtin).count();
        if !is_update && custom_count >= MAX_CUSTOM_EFFECTS {
            return Err(LedError::BadRequest(format!(
                "custom effect limit ({MAX_CUSTOM_EFFECTS}) reached"
            )));
        }

        let script_path = self.inner.led_dir.join("effects").join(format!("{id}.js"));
        atomic_write(&script_path, source.as_bytes())
            .map_err(|e| LedError::Internal(format!("failed to persist script: {e}")))?;

        // Retain existing overrides that still match the updated schema; drop stale ones.
        let mut retained_overrides = JsonMap::new();
        if let Some(prev) = g.effects.get(id) {
            for (k, v) in &prev.overrides {
                if let Some(field) = schema.get(k) {
                    if let Ok(valid) = validate_var_value(k, field, v) {
                        retained_overrides.insert(k.clone(), valid);
                    }
                }
            }
            if retained_overrides.len() != prev.overrides.len() {
                if retained_overrides.is_empty() {
                    let _ = remove_overrides(&self.inner.led_dir, id);
                } else {
                    let _ = save_overrides(&self.inner.led_dir, id, &retained_overrides);
                }
            }
        }

        let rec = EffectRecord {
            id: id.to_string(),
            builtin: false,
            meta,
            schema,
            overrides: retained_overrides,
            source,
        };
        let entry = rec.to_catalog_entry();
        g.effects.insert(id.to_string(), rec);

        if g.runtime.effect == id {
            g.effect_reload_gen = g.effect_reload_gen.wrapping_add(1);
            g.last_error = None;
            self.inner.cv.notify_all();
        }

        Ok(entry)
    }

    pub fn delete_custom_effect(&self, id: &str) -> Result<RuntimeResponse, LedError> {
        validate_effect_id(id)?;
        if is_builtin_id(id) {
            return Err(LedError::Conflict(format!(
                "cannot delete built-in effect '{id}'"
            )));
        }

        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !g.effects.contains_key(id) {
            return Err(LedError::NotFound(format!("effect '{id}' not found")));
        }

        let script_path = self.inner.led_dir.join("effects").join(format!("{id}.js"));
        if script_path.exists() {
            fs::remove_file(&script_path)
                .map_err(|e| LedError::Internal(format!("failed to delete script: {e}")))?;
        }
        let _ = remove_overrides(&self.inner.led_dir, id);
        g.effects.remove(id);

        if g.runtime.effect == id {
            g.runtime.effect = "None".to_string();
            save_runtime(&self.inner.led_dir, &g.runtime)?;
            g.effect_reload_gen = g.effect_reload_gen.wrapping_add(1);
            self.inner.cv.notify_all();
        }

        Ok(RuntimeResponse {
            version: g.runtime.version,
            on: g.runtime.on,
            effect: g.runtime.effect.clone(),
            rgb: g.runtime.rgb,
            led_speed: g.runtime.led_speed,
            last_error: g.last_error.clone(),
        })
    }

    pub fn put_effect_vars(
        &self,
        id: &str,
        patch: JsonMap<String, JsonValue>,
    ) -> Result<EffectVarsResponse, LedError> {
        validate_effect_id(id)?;
        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = g.effects.get(id) else {
            return Err(LedError::NotFound(format!("effect '{id}' not found")));
        };
        let validated = validate_vars_patch(&rec.schema, &patch)?;
        let mut merged = rec.overrides.clone();
        for (k, v) in validated {
            merged.insert(k, v);
        }
        save_overrides(&self.inner.led_dir, id, &merged)?;

        let rec_mut = g.effects.get_mut(id).unwrap();
        rec_mut.overrides = merged;
        let resp = EffectVarsResponse {
            id: id.to_string(),
            vars: rec_mut.effective_vars(),
            has_override: !rec_mut.overrides.is_empty(),
        };

        if g.runtime.effect == id {
            g.vars_reload_gen = g.vars_reload_gen.wrapping_add(1);
            self.inner.cv.notify_all();
        }
        Ok(resp)
    }

    pub fn delete_effect_vars(&self, id: &str) -> Result<EffectVarsResponse, LedError> {
        validate_effect_id(id)?;
        let mut g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !g.effects.contains_key(id) {
            return Err(LedError::NotFound(format!("effect '{id}' not found")));
        }
        remove_overrides(&self.inner.led_dir, id)?;

        let rec_mut = g.effects.get_mut(id).unwrap();
        rec_mut.overrides.clear();
        let resp = EffectVarsResponse {
            id: id.to_string(),
            vars: rec_mut.effective_vars(),
            has_override: false,
        };

        if g.runtime.effect == id {
            g.vars_reload_gen = g.vars_reload_gen.wrapping_add(1);
            self.inner.cv.notify_all();
        }
        Ok(resp)
    }
}

fn is_builtin_id(id: &str) -> bool {
    BUILTIN_EFFECTS.iter().any(|&(b, _)| b == id)
}

fn runtime_path(led_dir: &Path) -> PathBuf {
    led_dir.join("runtime.json")
}

fn load_runtime(led_dir: &Path) -> Option<LedRuntime> {
    let raw = fs::read_to_string(runtime_path(led_dir)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn save_runtime(led_dir: &Path, rt: &LedRuntime) -> Result<(), LedError> {
    let json = serde_json::to_string_pretty(rt)
        .map_err(|e| LedError::Internal(format!("failed to serialize runtime.json: {e}")))?;
    atomic_write(&runtime_path(led_dir), json.as_bytes())
        .map_err(|e| LedError::Internal(format!("failed to write runtime.json: {e}")))
}

fn save_overrides(
    led_dir: &Path,
    id: &str,
    overrides: &JsonMap<String, JsonValue>,
) -> Result<(), LedError> {
    let path = led_dir.join("overrides").join(format!("{id}.json"));
    let json = serde_json::to_string_pretty(overrides)
        .map_err(|e| LedError::Internal(format!("failed to serialize overrides: {e}")))?;
    atomic_write(&path, json.as_bytes())
        .map_err(|e| LedError::Internal(format!("failed to write overrides: {e}")))
}

fn remove_overrides(led_dir: &Path, id: &str) -> Result<(), LedError> {
    let path = led_dir.join("overrides").join(format!("{id}.json"));
    if path.exists() {
        fs::remove_file(&path)
            .map_err(|e| LedError::Internal(format!("failed to remove overrides: {e}")))?;
    }
    Ok(())
}

struct RenderTick {
    reload: Option<(String, String)>,
    vars_json: Option<String>,
    rgb: [f32; 3],
    speed: f64,
    effect_gen: u64,
    vars_gen: u64,
}

fn snapshot_render_tick(
    vm_loaded: bool,
    loaded_effect_gen: u64,
    loaded_vars_gen: u64,
    g: &EngineState,
) -> RenderTick {
    let need_reload = !vm_loaded || loaded_effect_gen != g.effect_reload_gen;
    let need_vars = need_reload || loaded_vars_gen != g.vars_reload_gen;

    let reload = if need_reload {
        let eff_id = g.runtime.effect.clone();
        let src = match g.effects.get(&eff_id) {
            Some(rec) => rec.source.clone(),
            None => BUILTIN_EFFECTS[0].1.to_string(),
        };
        Some((eff_id, src))
    } else {
        None
    };

    let vars_json = if need_vars {
        let vj = match g.effects.get(&g.runtime.effect) {
            Some(rec) => vars_to_js_json(&rec.schema, &rec.effective_vars()),
            None => "{}".to_string(),
        };
        Some(vj)
    } else {
        None
    };

    RenderTick {
        reload,
        vars_json,
        rgb: g.runtime.rgb,
        speed: g.runtime.led_speed,
        effect_gen: g.effect_reload_gen,
        vars_gen: g.vars_reload_gen,
    }
}

fn render_loop(inner: Arc<LedEngineInner>) {
    // shortcut: single unconnected UDP socket without multicast/retry, upgrade if remote UDP targets are ever needed
    let socket = UdpSocket::bind("127.0.0.1:0")
        .or_else(|_| UdpSocket::bind("0.0.0.0:0"))
        .ok();
    let mut pkt = [0u8; UDP_PACKET_BYTES];
    let mut vm: Option<SandboxVm> = None;
    let mut loaded_effect_gen: u64 = 0;
    let mut loaded_vars_gen: u64 = 0;
    let mut t: f64 = 0.0;
    let mut frame: u32 = 0;
    let mut consecutive_errors: u32 = 0;
    let mut next_tick = Instant::now();

    loop {
        let tick = {
            let mut g = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if g.shutdown {
                    return;
                }
                if g.runtime.on {
                    break;
                }
                // Sleep at 0% CPU while LED output is turned off.
                g = inner.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                next_tick = Instant::now();
            }

            snapshot_render_tick(vm.is_some(), loaded_effect_gen, loaded_vars_gen, &g)
        };

        if let Some((effect_id, source)) = tick.reload {
            let vars_json = tick.vars_json.as_deref().unwrap_or("{}");
            // Drop old VM and create a fresh Context/Runtime on every effect switch so
            // global/prototype mutations (e.g. Math.sin) cannot poison subsequent effects.
            vm = None;
            let new_vm = match SandboxVm::new() {
                Ok(v) => v,
                Err(e) => {
                    record_error(&inner, format!("VM init failed: {e}"));
                    thread::sleep(Duration::from_millis(200));
                    continue;
                }
            };
            match new_vm.load_effect(&effect_id, &source, Some(vars_json)) {
                Ok(_) => {
                    vm = Some(new_vm);
                    loaded_effect_gen = tick.effect_gen;
                    loaded_vars_gen = tick.vars_gen;
                    t = 0.0;
                    frame = 0;
                    consecutive_errors = 0;
                }
                Err(e) => {
                    consecutive_errors = MAX_CONSECUTIVE_ERRORS;
                    handle_frame_error(
                        &inner,
                        &mut vm,
                        &mut loaded_effect_gen,
                        &mut consecutive_errors,
                        e.to_string(),
                    );
                    continue;
                }
            }
        } else if let Some(vars_json) = tick.vars_json {
            if let Some(ref cur_vm) = vm {
                if cur_vm.set_vars(&vars_json).is_ok() {
                    loaded_vars_gen = tick.vars_gen;
                }
            }
        }

        let dt = if frame == 0 { 0.0 } else { FRAME_INTERVAL.as_secs_f64() };
        let res = vm
            .as_ref()
            .unwrap()
            .render_frame(t, dt, frame, tick.speed, tick.rgb, false);

        match res {
            Ok(floats) => {
                consecutive_errors = 0;
                pack_udp_frame(&floats, &mut pkt);
                if let Some(ref sock) = socket {
                    let _ = sock.send_to(&pkt, &inner.udp_target);
                }
                t += FRAME_INTERVAL.as_secs_f64() * tick.speed;
                frame = frame.wrapping_add(1);
            }
            Err(e) => {
                consecutive_errors += 1;
                handle_frame_error(
                    &inner,
                    &mut vm,
                    &mut loaded_effect_gen,
                    &mut consecutive_errors,
                    e.to_string(),
                );
            }
        }

        // Pace to 50 FPS (20 ms), waking early if runtime/vars/shutdown changes.
        next_tick += FRAME_INTERVAL;
        let now = Instant::now();
        if next_tick <= now {
            next_tick = now;
        } else {
            let wait = next_tick - now;
            let g = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if !g.shutdown
                && g.runtime.on
                && g.effect_reload_gen == tick.effect_gen
                && g.vars_reload_gen == tick.vars_gen
            {
                let _ = inner.cv.wait_timeout(g, wait);
            }
        }
    }
}

fn record_error(inner: &LedEngineInner, msg: String) {
    let mut g = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    g.last_error = Some(msg);
}

fn handle_frame_error(
    inner: &LedEngineInner,
    vm: &mut Option<SandboxVm>,
    loaded_effect_gen: &mut u64,
    consecutive_errors: &mut u32,
    msg: String,
) {
    let mut g = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    g.last_error = Some(msg);
    if *consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
        *consecutive_errors = 0;
        // Recreate VM cleanly to reclaim any leaked/OOM memory from the failing script.
        *vm = None;
        *loaded_effect_gen = 0;
        if g.runtime.effect != "None" {
            g.runtime.effect = "None".to_string();
            let _ = save_runtime(&inner.led_dir, &g.runtime);
            g.effect_reload_gen = g.effect_reload_gen.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_led_dir(name: &str) -> PathBuf {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "room_cal_led_test_{name}_{}_{ns}",
            std::process::id()
        ))
    }

    #[test]
    fn all_builtin_effects_render_finite_frames() {
        let vm = SandboxVm::new().unwrap();
        for &(id, src) in BUILTIN_EFFECTS {
            let (meta, schema) = vm.load_effect(id, src, None).unwrap_or_else(|e| {
                panic!("built-in effect '{id}' failed to load: {e}");
            });
            assert!(!meta.name.is_empty(), "{id} meta.name empty");
            assert!(schema.len() <= MAX_SCHEMA_FIELDS, "{id} schema > 12");
            for (frame_idx, t) in [(0u32, 0.0f64), (1, 0.5), (2, 1.35)] {
                let floats = vm
                    .render_frame(t, 0.02, frame_idx, 1.0, [0.8, 0.4, 0.2], true)
                    .unwrap_or_else(|e| panic!("'{id}' frame {frame_idx} failed: {e}"));
                for (i, &v) in floats.iter().enumerate() {
                    assert!(
                        v.is_finite() && (-0.001..=1.001).contains(&v),
                        "'{id}' led {} ch {} out of range: {v}",
                        i / 3,
                        i % 3
                    );
                }
            }
        }
    }

    #[test]
    fn matrix_and_plasma_vars_recoloring_changes_output() {
        let vm = SandboxVm::new().unwrap();

        // Matrix: default green -> override to pure red/magenta
        let matrix_src = BUILTIN_EFFECTS.iter().find(|&&(id, _)| id == "Matrix").unwrap().1;
        let (_, matrix_schema) = vm.load_effect("Matrix", matrix_src, None).unwrap();
        let green_frame = vm.render_frame(0.8, 0.02, 10, 1.0, [1.0, 1.0, 1.0], true).unwrap();

        let mut patch = JsonMap::new();
        patch.insert("head_color".into(), JsonValue::String("#ff0000".into()));
        patch.insert("trail_color".into(), JsonValue::String("#ff0044".into()));
        let red_vars = vars_to_js_json(&matrix_schema, &patch);
        vm.set_vars(&red_vars).unwrap();
        let red_frame = vm.render_frame(0.8, 0.02, 10, 1.0, [1.0, 1.0, 1.0], true).unwrap();

        let green_sum_g: f32 = green_frame.iter().skip(1).step_by(3).sum();
        let red_sum_r: f32 = red_frame.iter().step_by(3).sum();
        let red_sum_g: f32 = red_frame.iter().skip(1).step_by(3).sum();
        assert!(green_sum_g > 1.0, "default Matrix should emit green");
        assert!(red_sum_r > 1.0 && red_sum_g < 0.01, "recolored Matrix should emit red, not green");

        // Plasma: default palette -> pure blue palette
        let plasma_src = BUILTIN_EFFECTS.iter().find(|&&(id, _)| id == "Plasma").unwrap().1;
        let (_, plasma_schema) = vm.load_effect("Plasma", plasma_src, None).unwrap();
        let default_plasma = vm.render_frame(0.4, 0.02, 1, 1.0, [1.0, 1.0, 1.0], true).unwrap();

        let mut p_patch = JsonMap::new();
        p_patch.insert(
            "palette".into(),
            serde_json::json!(["#000022", "#0000ff"]),
        );
        vm.set_vars(&vars_to_js_json(&plasma_schema, &p_patch)).unwrap();
        let blue_plasma = vm.render_frame(0.4, 0.02, 1, 1.0, [1.0, 1.0, 1.0], true).unwrap();
        assert_ne!(default_plasma, blue_plasma);
        let blue_r: f32 = blue_plasma.iter().step_by(3).sum();
        let blue_b: f32 = blue_plasma.iter().skip(2).step_by(3).sum();
        assert!(blue_r < 0.001 && blue_b > 5.0);
    }

    #[test]
    fn fire_stateful_progression_across_frames() {
        let vm = SandboxVm::new().unwrap();
        let fire_src = BUILTIN_EFFECTS.iter().find(|&&(id, _)| id == "Fire").unwrap().1;
        vm.load_effect("Fire", fire_src, None).unwrap();

        let f0 = vm.render_frame(0.0, 0.02, 0, 1.0, [1.0, 1.0, 1.0], true).unwrap();
        let mut last = f0;
        for step in 1..=25u32 {
            last = vm
                .render_frame(step as f64 * 0.02, 0.02, step, 1.0, [1.0, 1.0, 1.0], true)
                .unwrap();
        }
        assert_ne!(f0, last, "Fire heat buffer must evolve across frames");
        // Verify heat rises into upper/middle panel LEDs (indices 0..40) after 25 frames
        let mid_energy: f32 = last[0..120].iter().sum();
        assert!(mid_energy > 0.1, "Fire flames should rise upward, got energy={mid_energy}");
    }

    #[test]
    fn sandbox_rejects_infinite_loop_oom_and_syntax_errors() {
        // Infinite loop in render must terminate quickly via 5 ms interrupt handler
        let inf_src = r#"({
            meta: { name: "Hang" },
            schema: {},
            render() { while (true) {} }
        })"#;
        let start = Instant::now();
        let err = dry_run_validate_script("hang", inf_src).unwrap_err();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "infinite loop took too long: {elapsed:?}"
        );
        assert!(
            err.to_string().contains("timeout") || err.to_string().contains("interrupted"),
            "unexpected error: {err}"
        );

        // OOM allocation must fail cleanly within 4 MiB limit
        let oom_src = r#"({
            meta: { name: "OOM" },
            schema: {},
            render() {
                const a = [];
                for (let i = 0; i < 1000000; i++) a.push(new Float64Array(1024));
            }
        })"#;
        assert!(dry_run_validate_script("oom", oom_src).is_err());

        // Syntax error must fail with clear error message
        let syn_src = "({ meta: { name: 'Bad' }, render( { })";
        let syn_err = dry_run_validate_script("bad", syn_src).unwrap_err();
        assert!(
            syn_err.to_string().contains("SyntaxError"),
            "expected SyntaxError, got: {syn_err}"
        );

        // Non-finite NaN output must be rejected at dry-run
        let nan_src = r#"({
            meta: { name: "NaN" },
            schema: {},
            render(ctx, vars, state, LEDS, out) { out[0] = NaN; }
        })"#;
        let nan_err = dry_run_validate_script("nan", nan_src).unwrap_err();
        assert!(nan_err.to_string().contains("non-finite"), "got: {nan_err}");
    }

    #[test]
    fn path_traversal_rejected_in_effect_id() {
        for bad in ["", "../etc", "a/b", "a\\b", "..", "foo.js", "a b", "x".repeat(33).as_str()] {
            assert!(
                validate_effect_id(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
        for good in ["MyEffect", "neon_pulse-2", "a", "0123456789_abcdef-ABCDEF"] {
            assert!(validate_effect_id(good).is_ok(), "expected '{good}' to be accepted");
        }
    }

    #[test]
    fn udp_packet_encoding_matches_phase1_contract() {
        let mut floats = [0.0f32; FRAME_FLOATS];
        floats[0] = 0.25;
        floats[1] = 1.5; // clamp -> 1.0
        floats[2] = -0.2; // clamp -> 0.0
        floats[3] = f32::NAN; // -> 0.0
        floats[4] = f32::INFINITY; // -> 0.0
        floats[FRAME_FLOATS - 1] = 0.75;

        let mut pkt = [0u8; UDP_PACKET_BYTES];
        pack_udp_frame(&floats, &mut pkt);
        assert_eq!(pkt.len(), 1060);
        assert_eq!(&pkt[0..4], &[b'E', b'L', 1u8, 0u8]);

        let read_f32 = |idx: usize| -> f32 {
            let off = 4 + idx * 4;
            f32::from_le_bytes([pkt[off], pkt[off + 1], pkt[off + 2], pkt[off + 3]])
        };
        assert_eq!(read_f32(0), 0.25);
        assert_eq!(read_f32(1), 1.0);
        assert_eq!(read_f32(2), 0.0);
        assert_eq!(read_f32(3), 0.0);
        assert_eq!(read_f32(4), 0.0);
        assert_eq!(read_f32(FRAME_FLOATS - 1), 0.75);
    }

    #[test]
    fn three_strike_live_fallback_and_udp_output() {
        let dir = temp_led_dir("fallback");
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let udp_addr = rx.local_addr().unwrap().to_string();

        let engine = LedEngine::start(dir.clone(), udp_addr).unwrap();

        // Script passes 2 dry-run frames (frame 0 & 1), then throws on every frame >= 2!
        let flaky_src = r#"({
            meta: { name: "Flaky" },
            schema: {},
            render(ctx, vars, state, LEDS, out) {
                if (ctx.frame >= 2) throw new Error("boom on live frame");
                ctx.set(out, 0, 0.2, 0.4, 0.6);
            }
        })"#;
        engine.put_custom_effect("flaky", flaky_src.to_string()).unwrap();
        engine
            .update_runtime(RuntimeUpdateRequest {
                on: Some(true),
                effect: Some("flaky".to_string()),
                rgb: Some([0.9, 0.2, 0.1]),
                led_speed: Some(1.0),
                vars: None,
            })
            .unwrap();

        // Wait up to 1.5s for 3 strikes -> automatic fallback to "None"
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut fell_back = false;
        while Instant::now() < deadline {
            let rt = engine.get_runtime();
            if rt.effect == "None" && rt.last_error.as_deref().unwrap_or("").contains("boom") {
                fell_back = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(fell_back, "expected 3-strike fallback to None, got {:?}", engine.get_runtime());

        // Drain queued frames and verify we now receive solid None [0.9, 0.2, 0.1] UDP packets
        let mut buf = [0u8; 2048];
        let mut saw_none_solid = false;
        let rx_deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < rx_deadline {
            if let Ok((n, _)) = rx.recv_from(&mut buf) {
                if n == UDP_PACKET_BYTES && buf[0..4] == [b'E', b'L', 1, 0] {
                    let r0 = f32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    let g0 = f32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
                    let b0 = f32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
                    if (r0 - 0.9).abs() < 1e-4 && (g0 - 0.2).abs() < 1e-4 && (b0 - 0.1).abs() < 1e-4
                    {
                        saw_none_solid = true;
                        break;
                    }
                }
            }
        }
        assert!(saw_none_solid, "expected fallback None solid RGB UDP packets");

        engine.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_persistence_survives_engine_reload() {
        let dir = temp_led_dir("persist");
        let custom_src = r##"({
            meta: { name: "Gold", description: "Warm gold wash" },
            schema: {
                tint: { type: "color", label: "Tint", default: "#ffcc00" },
                gain: { type: "number", label: "Gain", min: 0.1, max: 1.0, step: 0.1, default: 0.8 }
            },
            render(ctx, vars, state, LEDS, out) {
                const c = vars.tint;
                const g = vars.gain;
                for (let i = 0; i < 88; i++) ctx.set(out, i, c[0] * g, c[1] * g, c[2] * g);
            }
        })"##;

        {
            let eng = LedEngine::start(dir.clone(), "127.0.0.1:16053".to_string()).unwrap();
            eng.put_custom_effect("gold_wash", custom_src.to_string()).unwrap();
            let mut patch = JsonMap::new();
            patch.insert("gain".into(), serde_json::json!(0.5));
            eng.put_effect_vars("gold_wash", patch).unwrap();
            eng.update_runtime(RuntimeUpdateRequest {
                on: Some(false),
                effect: Some("gold_wash".to_string()),
                rgb: Some([0.3, 0.6, 0.9]),
                led_speed: Some(1.75),
                vars: None,
            })
            .unwrap();
            eng.shutdown();
        }

        // Reload fresh engine from the same directory
        let eng2 = LedEngine::start(dir.clone(), "127.0.0.1:16053".to_string()).unwrap();
        let cat = eng2.get_catalog();
        assert_eq!(cat.runtime.effect, "gold_wash");
        assert_eq!(cat.runtime.rgb, [0.3, 0.6, 0.9]);
        assert_eq!(cat.runtime.led_speed, 1.75);
        let gold = cat.effects.iter().find(|e| e.id == "gold_wash").expect("custom effect persisted");
        assert!(!gold.builtin);
        assert!(gold.has_override);
        assert_eq!(gold.vars.get("gain").and_then(|v| v.as_f64()), Some(0.5));

        eng2.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_meta_and_schema_enforces_interrupt_deadline() {
        for (label, src) in [
            (
                "meta getter infinite loop",
                r#"({ get meta() { while (true) {} }, render() {} })"#,
            ),
            (
                "meta toJSON infinite loop",
                r#"({ meta: { toJSON() { while (true) {} } }, render() {} })"#,
            ),
            (
                "schema getter infinite loop",
                r#"({ meta: { name: "S" }, get schema() { while (true) {} }, render() {} })"#,
            ),
            (
                "schema toJSON infinite loop",
                r#"({ meta: { name: "S" }, schema: { toJSON() { while (true) {} } }, render() {} })"#,
            ),
            (
                "render getter infinite loop",
                r#"({ get render() { while (true) {} } })"#,
            ),
        ] {
            let start = Instant::now();
            let err = dry_run_validate_script("evil", src)
                .expect_err(&format!("{label} must be rejected"));
            let elapsed = start.elapsed();
            assert!(
                elapsed < Duration::from_millis(500),
                "{label} took too long: {elapsed:?}"
            );
            assert!(
                err.to_string().contains("timeout") || err.to_string().contains("interrupted"),
                "{label} unexpected error: {err}"
            );
        }
    }

    #[test]
    fn snapshot_render_tick_skips_allocations_on_steady_state_frames() {
        let mut effects = BTreeMap::new();
        effects.insert(
            "None".to_string(),
            EffectRecord {
                id: "None".to_string(),
                builtin: true,
                meta: EffectMeta {
                    name: "Solid".to_string(),
                    description: String::new(),
                },
                schema: BTreeMap::new(),
                overrides: JsonMap::new(),
                source: BUILTIN_EFFECTS[0].1.to_string(),
            },
        );
        let mut st = EngineState {
            runtime: LedRuntime::default(),
            effects,
            last_error: None,
            effect_reload_gen: 1,
            vars_reload_gen: 1,
            shutdown: false,
        };

        let first = snapshot_render_tick(false, 0, 0, &st);
        assert!(first.reload.is_some());
        assert!(first.vars_json.is_some());

        // Steady-state frame: matching generations + loaded VM must skip cloning source and serializing vars.
        let steady = snapshot_render_tick(true, 1, 1, &st);
        assert!(steady.reload.is_none());
        assert!(steady.vars_json.is_none());

        // Vars-only update: must serialize vars without reloading effect source.
        st.vars_reload_gen = 2;
        let vars_only = snapshot_render_tick(true, 1, 1, &st);
        assert!(vars_only.reload.is_none());
        assert!(vars_only.vars_json.is_some());

        // Effect switch: must reload both source and vars.
        st.effect_reload_gen = 2;
        let switched = snapshot_render_tick(true, 1, 2, &st);
        assert!(switched.reload.is_some());
        assert!(switched.vars_json.is_some());
    }

    #[test]
    fn effect_switch_recreates_vm_preventing_global_pollution() {
        let dir = temp_led_dir("vm_isolation");
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
        let udp_addr = rx.local_addr().unwrap().to_string();

        let engine = LedEngine::start(dir.clone(), udp_addr).unwrap();

        // Malicious script overwrites Math.sin = () => 0 and writes a distinct marker color (0.0, 1.0, 0.0).
        let poison_src = r#"({
            meta: { name: "Poison" },
            schema: {},
            render(ctx, vars, state, LEDS, out) {
                Math.sin = () => 0;
                for (let i = 0; i < 88; i++) ctx.set(out, i, 0.0, 1.0, 0.0);
            }
        })"#;
        engine.put_custom_effect("poison", poison_src.to_string()).unwrap();
        engine
            .update_runtime(RuntimeUpdateRequest {
                on: Some(true),
                effect: Some("poison".to_string()),
                rgb: Some([1.0, 1.0, 1.0]),
                led_speed: Some(1.0),
                vars: None,
            })
            .unwrap();

        // Wait until at least one poisoned green frame is emitted (confirming Math.sin = () => 0 ran).
        let mut buf = [0u8; 2048];
        let mut saw_poison = false;
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if let Ok((n, _)) = rx.recv_from(&mut buf) {
                if n == UDP_PACKET_BYTES && buf[0..4] == [b'E', b'L', 1, 0] {
                    let r0 = f32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    let g0 = f32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
                    let b0 = f32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]);
                    if r0 < 0.01 && g0 > 0.99 && b0 < 0.01 {
                        saw_poison = true;
                        break;
                    }
                }
            }
        }
        assert!(saw_poison, "expected poison script to render live frames");

        // Switch to built-in "Waves". If Math.sin remained poisoned (() => 0), every LED in
        // Waves would render identically; with a fresh VM, spatial sine variance is preserved.
        engine
            .update_runtime(RuntimeUpdateRequest {
                on: Some(true),
                effect: Some("Waves".to_string()),
                rgb: Some([1.0, 1.0, 1.0]),
                led_speed: Some(1.0),
                vars: None,
            })
            .unwrap();

        let mut saw_unpoisoned_waves = false;
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if let Ok((n, _)) = rx.recv_from(&mut buf) {
                if n == UDP_PACKET_BYTES && buf[0..4] == [b'E', b'L', 1, 0] {
                    let mut min_b = f32::INFINITY;
                    let mut max_b = f32::NEG_INFINITY;
                    for led in 0..LED_COUNT {
                        let off = 4 + (led * 3 + 2) * 4;
                        let b = f32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
                        min_b = min_b.min(b);
                        max_b = max_b.max(b);
                    }
                    // Waves uses blue-cyan crest (#1abaff); unpoisoned Math.sin produces wide spatial spread.
                    if max_b - min_b > 0.4 {
                        saw_unpoisoned_waves = true;
                        break;
                    }
                }
            }
        }
        assert!(
            saw_unpoisoned_waves,
            "Waves output had no spatial sine variance after switching from Math.sin-poisoning script"
        );

        engine.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
