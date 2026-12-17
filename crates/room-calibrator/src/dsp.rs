use serde::{Deserialize, Serialize};
use std::f64::consts::PI;
use std::fmt::Write;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHUNK_SIZE: u32 = 512;
pub const MIN_GAIN_DB: f64 = -9.0;
pub const MAX_GAIN_DB: f64 = 6.0;
pub const LIMITER_CLIP_LIMIT_DB: f64 = -0.5;
pub const PREAMP_HEADROOM_DB: f64 = 0.5;
pub const MAX_LOUDNESS_LEVELING: u8 = 100;

/// Two-stage CamillaDSP Compressor parameters derived from a single 0..=100 leveling strength.
///
/// NOTE: CamillaDSP's `Compressor::sum_monitor_channels` sums L + R without dividing by 2,
/// so correlated stereo signals measure ~+6.02 dB higher than per-channel dBFS.
/// Thresholds below account for this +6 dB offset so normal speech/music (~-18 dBFS/ch,
/// ~-12 dB summed) remains within +/-1 dB across the entire 0..100% slider range, while
/// quiet content rises up to +6.5..+8 dB and loud peaks are tamed smoothly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CompressorStageParams {
    pub attack_sec: f64,
    pub release_sec: f64,
    pub threshold_db: f64,
    pub factor: f64,
    pub makeup_gain_db: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelingProfile {
    pub slow: CompressorStageParams,
    pub fast: CompressorStageParams,
}

/// Map `leveling` (`0..=100`) to a smooth two-stage compressor profile, or `None` when `0`.
pub fn compute_leveling_profile(leveling: u8) -> Option<LevelingProfile> {
    let clamped = leveling.min(MAX_LOUDNESS_LEVELING);
    if clamped == 0 {
        return None;
    }
    let p = clamped as f64 / 100.0;

    // Stage 1: Slow loudness leveler (tracks program loudness across tracks/videos/TTS
    // without rhythmic pumping on drum hits). Makeup gain is capped at +7.5 dB to avoid
    // lifting background noise in quiet pauses (and avoids CamillaDSP's hard-step NoiseGate).
    let slow = CompressorStageParams {
        attack_sec: 0.08,
        release_sec: 1.20,
        threshold_db: round2(-14.0 - 10.0 * p), // -14.0 .. -24.0 dB (summed L+R)
        factor: round2(1.5 + 2.5 * p),          // 1.5:1 .. 4.0:1
        makeup_gain_db: round2(7.5 * p),        // 0.0 .. +7.5 dB
    };

    // Stage 2: Fast transient/peak tamer (catches sudden loud ads/explosions without
    // adding extra makeup gain).
    let fast = CompressorStageParams {
        attack_sec: 0.01,
        release_sec: 0.18,
        threshold_db: round2(-8.0 - 4.0 * p), // -8.0 .. -12.0 dB (summed L+R)
        factor: round2(1.5 + 2.5 * p),        // 1.5:1 .. 4.0:1
        makeup_gain_db: 0.0,
    };

    Some(LevelingProfile { slow, fast })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilterType {
    Peak,
    LowShelf,
    HighShelf,
}

impl FilterType {
    pub fn from_vqe(raw: i32) -> Option<Self> {
        match raw {
            0 => Some(Self::Peak),
            1 => Some(Self::LowShelf),
            2 => Some(Self::HighShelf),
            _ => None,
        }
    }

    pub fn camilladsp_name(self) -> &'static str {
        match self {
            Self::Peak => "Peaking",
            Self::LowShelf => "Lowshelf",
            Self::HighShelf => "Highshelf",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawBand {
    pub min_freq_hz: f32,
    pub max_freq_hz: f32,
    pub gain_db: f32,
    pub filter_type: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CalibratedBand {
    pub index: usize,
    pub filter_type: FilterType,
    pub min_freq_hz: f64,
    pub max_freq_hz: f64,
    pub freq_hz: f64,
    pub bandwidth_hz: f64,
    pub q: f64,
    pub raw_gain_db: f64,
    pub gain_db: f64,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

/// Convert raw `YandexVqeC_EqualizerConfig` bands into validated, gain-clamped `CalibratedBand`s.
/// Invalid/NaN/out-of-range bands are skipped; returns an empty Vec if none are valid.
pub fn convert_bands(raw: &[RawBand]) -> Vec<CalibratedBand> {
    let mut out = Vec::with_capacity(raw.len());
    for (idx, b) in raw.iter().enumerate() {
        let f_min = b.min_freq_hz as f64;
        let f_max = b.max_freq_hz as f64;
        let raw_gain = b.gain_db as f64;
        if !f_min.is_finite() || !f_max.is_finite() || !raw_gain.is_finite() {
            continue;
        }
        let Some(ft) = FilterType::from_vqe(b.filter_type) else {
            continue;
        };
        let bw = f_max - f_min;
        let fc = 0.5 * (f_min + f_max);
        if bw <= 0.0 || !(20.0..22_000.0).contains(&fc) {
            continue;
        }
        let q = match ft {
            FilterType::Peak => (fc / bw).clamp(0.4, 8.0),
            FilterType::LowShelf | FilterType::HighShelf => (fc / bw).clamp(0.5, 1.414),
        };
        let gain_db = raw_gain.clamp(MIN_GAIN_DB, MAX_GAIN_DB);
        out.push(CalibratedBand {
            index: idx,
            filter_type: ft,
            min_freq_hz: round2(f_min),
            max_freq_hz: round2(f_max),
            freq_hz: round2(fc),
            bandwidth_hz: round2(bw),
            q: round3(q),
            raw_gain_db: round2(raw_gain),
            gain_db: round2(gain_db),
        });
    }
    out
}

#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a0: f64,
    a1: f64,
    a2: f64,
}

impl BiquadCoeffs {
    fn from_band(band: &CalibratedBand, fs: f64) -> Self {
        let w0 = 2.0 * PI * band.freq_hz / fs;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let a = 10f64.powf(band.gain_db / 40.0);
        let alpha = sin_w0 / (2.0 * band.q);
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;

        match band.filter_type {
            FilterType::Peak => Self {
                b0: 1.0 + alpha * a,
                b1: -2.0 * cos_w0,
                b2: 1.0 - alpha * a,
                a0: 1.0 + alpha / a,
                a1: -2.0 * cos_w0,
                a2: 1.0 - alpha / a,
            },
            FilterType::LowShelf => Self {
                b0: a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                b1: 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                b2: a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                a0: (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                a1: -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                a2: (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
            },
            FilterType::HighShelf => Self {
                b0: a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                b1: -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                b2: a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
                a0: (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                a1: 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                a2: (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
            },
        }
    }

    fn mag_sq_at(&self, w: f64) -> f64 {
        let cos1 = w.cos();
        let sin1 = w.sin();
        let cos2 = (2.0 * w).cos();
        let sin2 = (2.0 * w).sin();

        let num_re = self.b0 + self.b1 * cos1 + self.b2 * cos2;
        let num_im = -self.b1 * sin1 - self.b2 * sin2;
        let den_re = self.a0 + self.a1 * cos1 + self.a2 * cos2;
        let den_im = -self.a1 * sin1 - self.a2 * sin2;

        let num_sq = num_re * num_re + num_im * num_im;
        let den_sq = den_re * den_re + den_im * den_im;
        if den_sq <= 1e-30 {
            1.0
        } else {
            num_sq / den_sq
        }
    }
}

/// Compute cascaded peak boost across 20..20000 Hz (512 log-spaced points) and return
/// a strictly non-positive `preamp_db <= 0.0` with `0.5 dB` headroom when any boost exists.
pub fn compute_auto_preamp_db(bands: &[CalibratedBand], sample_rate: f64) -> f64 {
    if bands.is_empty() {
        return 0.0;
    }
    let coeffs: Vec<BiquadCoeffs> = bands
        .iter()
        .map(|b| BiquadCoeffs::from_band(b, sample_rate))
        .collect();

    const N_PTS: usize = 512;
    let f_min = 20.0_f64;
    let f_max = 20_000.0_f64;
    let log_min = f_min.ln();
    let log_max = f_max.ln();

    let mut max_boost_db = 0.0_f64;
    for i in 0..N_PTS {
        let t = i as f64 / (N_PTS - 1) as f64;
        let freq = (log_min + t * (log_max - log_min)).exp();
        let w = 2.0 * PI * freq / sample_rate;
        let mut total_mag_sq = 1.0_f64;
        for c in &coeffs {
            total_mag_sq *= c.mag_sq_at(w);
        }
        let db = 10.0 * total_mag_sq.max(1e-30).log10();
        if db > max_boost_db {
            max_boost_db = db;
        }
    }

    if max_boost_db > 0.001 {
        -round2(max_boost_db + PREAMP_HEADROOM_DB)
    } else {
        0.0
    }
}

fn devices_header() -> String {
    format!(
        "devices:\n  samplerate: {SAMPLE_RATE}\n  chunksize: {CHUNK_SIZE}\n  queuelimit: 4\n  silence_threshold: 0\n  silence_timeout: 0\n  capture:\n    type: Alsa\n    channels: 2\n    device: \"hw:Loopback,1,0\"\n    format: S16LE\n  playback:\n    type: Alsa\n    channels: 2\n    device: \"hw:0,0\"\n    format: S16LE\n"
    )
}

/// Generate clean flat/bypass CamillaDSP v3.0.1 YAML (`pipeline: []`).
pub fn generate_bypass_config() -> String {
    let mut yml = devices_header();
    yml.push_str("\npipeline: []\n");
    yml
}

/// Generate calibrated CamillaDSP v3.0.1 YAML (room EQ only, leveling = 0):
/// `Gain` (`preamp_db`) -> each `Biquad` band -> protective `Limiter` (`-0.5 dB`, `soft_clip: true`).
#[allow(dead_code)]
pub fn generate_calibrated_config(bands: &[CalibratedBand], preamp_db: f64) -> String {
    generate_active_config(true, bands, preamp_db, 0)
}

/// Generate active CamillaDSP v3.0.1 YAML combining optional Room Correction EQ and optional
/// two-stage loudness leveling, always protected by a final soft-clip `Limiter` (`-0.5 dB`).
///
/// Pipeline order when both are enabled:
/// `Room EQ (preamp -> Biquad bands)` -> `leveler_slow` -> `leveler_fast` -> `limiter`.
/// Running Room EQ first prevents room resonance peaks from falsely triggering compression.
/// When neither Room EQ nor leveling is active, returns clean flat bypass (`pipeline: []`).
pub fn generate_active_config(
    room_eq_enabled: bool,
    bands: &[CalibratedBand],
    preamp_db: f64,
    loudness_leveling: u8,
) -> String {
    let apply_eq = room_eq_enabled && !bands.is_empty();
    let leveling = compute_leveling_profile(loudness_leveling);
    if !apply_eq && leveling.is_none() {
        return generate_bypass_config();
    }

    let mut yml = devices_header();
    yml.push_str("\nfilters:\n");

    let mut eq_names = Vec::new();
    if apply_eq {
        let _ = writeln!(
            yml,
            "  preamp:\n    type: Gain\n    parameters:\n      gain: {:.2}\n      inverted: false\n      mute: false",
            preamp_db.min(0.0)
        );
        eq_names.push("preamp".to_string());
        for (i, b) in bands.iter().enumerate() {
            let name = format!("rc_band_{i}");
            let _ = writeln!(
                yml,
                "  {name}:\n    type: Biquad\n    parameters:\n      type: {}\n      freq: {:.2}\n      q: {:.3}\n      gain: {:.2}",
                b.filter_type.camilladsp_name(),
                b.freq_hz,
                b.q,
                b.gain_db
            );
            eq_names.push(name);
        }
    }

    let _ = writeln!(
        yml,
        "  limiter:\n    type: Limiter\n    parameters:\n      clip_limit: {:.2}\n      soft_clip: true",
        LIMITER_CLIP_LIMIT_DB
    );

    if let Some(prof) = leveling {
        yml.push_str("\nprocessors:\n");
        let _ = writeln!(
            yml,
            "  leveler_slow:\n    type: Compressor\n    parameters:\n      channels: 2\n      monitor_channels: [0, 1]\n      process_channels: [0, 1]\n      attack: {:.3}\n      release: {:.3}\n      threshold: {:.2}\n      factor: {:.2}\n      makeup_gain: {:.2}",
            prof.slow.attack_sec,
            prof.slow.release_sec,
            prof.slow.threshold_db,
            prof.slow.factor,
            prof.slow.makeup_gain_db
        );
        let _ = writeln!(
            yml,
            "  leveler_fast:\n    type: Compressor\n    parameters:\n      channels: 2\n      monitor_channels: [0, 1]\n      process_channels: [0, 1]\n      attack: {:.3}\n      release: {:.3}\n      threshold: {:.2}\n      factor: {:.2}\n      makeup_gain: {:.2}",
            prof.fast.attack_sec,
            prof.fast.release_sec,
            prof.fast.threshold_db,
            prof.fast.factor,
            prof.fast.makeup_gain_db
        );
    }

    yml.push_str("\npipeline:\n");
    if apply_eq && leveling.is_none() {
        // Preserve compact single Filter step when only Room EQ is active
        yml.push_str("  - type: Filter\n    channels: [0, 1]\n    names:\n");
        for n in eq_names {
            let _ = writeln!(yml, "      - {n}");
        }
        let _ = writeln!(yml, "      - limiter");
    } else {
        if apply_eq {
            yml.push_str("  - type: Filter\n    channels: [0, 1]\n    names:\n");
            for n in eq_names {
                let _ = writeln!(yml, "      - {n}");
            }
        }
        if leveling.is_some() {
            yml.push_str("  - type: Processor\n    name: leveler_slow\n");
            yml.push_str("  - type: Processor\n    name: leveler_fast\n");
        }
        yml.push_str("  - type: Filter\n    channels: [0, 1]\n    names:\n      - limiter\n");
    }
    yml
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_and_filters_invalid_bands() {
        let raw = vec![
            RawBand { min_freq_hz: 60.0, max_freq_hz: 95.8943, gain_db: -12.5, filter_type: 0 },
            RawBand { min_freq_hz: 244.95, max_freq_hz: 391.49, gain_db: 7.5, filter_type: 0 },
            RawBand { min_freq_hz: 1250.0, max_freq_hz: 1750.0, gain_db: -0.01, filter_type: 2 },
            RawBand { min_freq_hz: f32::NAN, max_freq_hz: 200.0, gain_db: 1.0, filter_type: 0 },
            RawBand { min_freq_hz: 500.0, max_freq_hz: 400.0, gain_db: 1.0, filter_type: 0 },
            RawBand { min_freq_hz: 5.0, max_freq_hz: 15.0, gain_db: 1.0, filter_type: 0 },
            RawBand { min_freq_hz: 100.0, max_freq_hz: 200.0, gain_db: 1.0, filter_type: 99 },
        ];
        let out = convert_bands(&raw);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].filter_type, FilterType::Peak);
        assert_eq!(out[0].raw_gain_db, -12.5);
        assert_eq!(out[0].gain_db, -9.0);
        assert_eq!(out[1].raw_gain_db, 7.5);
        assert_eq!(out[1].gain_db, 6.0);
        assert_eq!(out[2].filter_type, FilterType::HighShelf);
        assert!(out[2].q >= 0.5 && out[2].q <= 1.414);
    }

    #[test]
    fn preamp_is_zero_for_cuts_only_and_negative_for_boosts() {
        let cuts = convert_bands(&[
            RawBand { min_freq_hz: 60.0, max_freq_hz: 100.0, gain_db: -4.0, filter_type: 0 },
            RawBand { min_freq_hz: 200.0, max_freq_hz: 400.0, gain_db: -2.0, filter_type: 0 },
        ]);
        assert_eq!(compute_auto_preamp_db(&cuts, 48_000.0), 0.0);

        let boosted = convert_bands(&[
            RawBand { min_freq_hz: 244.95, max_freq_hz: 391.49, gain_db: 2.42, filter_type: 0 },
            RawBand { min_freq_hz: 391.49, max_freq_hz: 625.69, gain_db: 1.96, filter_type: 0 },
        ]);
        let preamp = compute_auto_preamp_db(&boosted, 48_000.0);
        assert!(preamp < -2.42, "expected preamp < -2.42, got {preamp}");
        assert!(preamp > -5.5, "expected reasonable preamp, got {preamp}");

        let shelves = convert_bands(&[
            RawBand { min_freq_hz: 60.0, max_freq_hz: 120.0, gain_db: 3.0, filter_type: 1 },
            RawBand { min_freq_hz: 1250.0, max_freq_hz: 1750.0, gain_db: 2.0, filter_type: 2 },
        ]);
        let shelf_preamp = compute_auto_preamp_db(&shelves, 48_000.0);
        assert!(shelf_preamp <= -3.4, "expected shelf preamp <= -3.4, got {shelf_preamp}");
    }

    #[test]
    fn bypass_and_calibrated_yaml_structure() {
        let bypass = generate_bypass_config();
        assert!(bypass.contains("pipeline: []"));
        assert!(!bypass.contains("Limiter"));

        let bands = convert_bands(&[
            RawBand { min_freq_hz: 244.95, max_freq_hz: 391.49, gain_db: 2.42, filter_type: 0 },
        ]);
        let preamp = compute_auto_preamp_db(&bands, 48_000.0);
        let cal = generate_calibrated_config(&bands, preamp);
        assert!(cal.contains("type: Gain"));
        assert!(cal.contains("type: Biquad"));
        assert!(cal.contains("type: Peaking"));
        assert!(cal.contains("type: Limiter"));
        assert!(cal.contains("clip_limit: -0.50"));
        assert!(cal.contains("soft_clip: true"));
        assert!(!cal.contains("processors:"));
    }

    #[test]
    fn leveling_profile_bounds_and_active_config_combinations() {
        assert!(compute_leveling_profile(0).is_none());

        let low = compute_leveling_profile(25).unwrap();
        let mid = compute_leveling_profile(50).unwrap();
        let high = compute_leveling_profile(100).unwrap();
        assert_eq!(compute_leveling_profile(250).unwrap(), high);

        assert!(low.slow.attack_sec > 0.0 && low.slow.release_sec > low.slow.attack_sec);
        assert!(low.fast.attack_sec > 0.0 && low.fast.release_sec > low.fast.attack_sec);
        assert!(low.slow.threshold_db > mid.slow.threshold_db && mid.slow.threshold_db > high.slow.threshold_db);
        assert!(low.slow.factor < mid.slow.factor && mid.slow.factor < high.slow.factor);
        assert!(high.slow.makeup_gain_db <= 7.5 && high.fast.makeup_gain_db == 0.0);

        // 1. Neither Room EQ nor leveling -> pure bypass
        let flat = generate_active_config(false, &[], 0.0, 0);
        assert!(flat.contains("pipeline: []"));
        assert!(!flat.contains("processors:"));

        // 2. Leveling only (uncalibrated device) -> compressors + limiter, no EQ
        let lvl_only = generate_active_config(false, &[], 0.0, 60);
        assert!(lvl_only.contains("processors:"));
        assert!(lvl_only.contains("leveler_slow:"));
        assert!(lvl_only.contains("leveler_fast:"));
        assert!(lvl_only.contains("type: Compressor"));
        assert!(lvl_only.contains("type: Limiter"));
        assert!(!lvl_only.contains("preamp:"));
        assert!(!lvl_only.contains("rc_band_"));
        let slow_pos = lvl_only.find("name: leveler_slow").unwrap();
        let fast_pos = lvl_only.find("name: leveler_fast").unwrap();
        let lim_pos = lvl_only.rfind("- limiter").unwrap();
        assert!(slow_pos < fast_pos && fast_pos < lim_pos);

        // 3. Both Room EQ and leveling -> EQ before compressors before limiter
        let bands = convert_bands(&[
            RawBand { min_freq_hz: 244.95, max_freq_hz: 391.49, gain_db: 2.42, filter_type: 0 },
        ]);
        let preamp = compute_auto_preamp_db(&bands, 48_000.0);
        let both = generate_active_config(true, &bands, preamp, 80);
        let eq_pos = both.find("- rc_band_0").unwrap();
        let slow_pos = both.find("name: leveler_slow").unwrap();
        let fast_pos = both.find("name: leveler_fast").unwrap();
        let lim_pos = both.rfind("- limiter").unwrap();
        assert!(eq_pos < slow_pos && slow_pos < fast_pos && fast_pos < lim_pos);
    }
}
