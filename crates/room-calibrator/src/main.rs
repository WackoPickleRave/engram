mod calibrate;
mod dsp;
mod led_engine;
mod server;
mod state;
mod ws;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

use calibrate::{cleanup_stale_lease, run_calibration, CalibrateOptions};
use dsp::MAX_LOUDNESS_LEVELING;
use state::{load_state, save_state, sync_configs, StatusResponse, DEFAULT_PRESET, DEFAULT_STATE_DIR};
use ws::DEFAULT_WS_URL;

#[derive(Parser)]
#[command(name = "room-calibrator", about = "Station 2 room calibration & CamillaDSP controller")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run live room calibration using libyandex_evil.so and apply to CamillaDSP
    Calibrate {
        #[arg(long, default_value = DEFAULT_WS_URL)]
        ws: String,
        #[arg(long, default_value = DEFAULT_STATE_DIR)]
        state_dir: PathBuf,
        #[arg(long, default_value_t = 45)]
        timeout: u64,
        #[arg(long, default_value = DEFAULT_PRESET)]
        preset: String,
    },
    /// Toggle room correction enabled/disabled without interrupting audio
    Toggle {
        #[arg(long, action = clap::ArgAction::Set)]
        enabled: bool,
        #[arg(long, default_value = DEFAULT_WS_URL)]
        ws: String,
        #[arg(long, default_value = DEFAULT_STATE_DIR)]
        state_dir: PathBuf,
    },
    /// Set loudness leveling strength (0..=100) without interrupting audio
    Leveling {
        #[arg(long)]
        leveling: u8,
        #[arg(long, default_value = DEFAULT_WS_URL)]
        ws: String,
        #[arg(long, default_value = DEFAULT_STATE_DIR)]
        state_dir: PathBuf,
    },
    /// Print current calibration status and CamillaDSP state as JSON
    Status {
        #[arg(long, default_value = DEFAULT_WS_URL)]
        ws: String,
        #[arg(long, default_value = DEFAULT_STATE_DIR)]
        state_dir: PathBuf,
    },
    /// Ensure bypass.yml, calibrated.yml, and active config.yml match state.json
    SyncConfig {
        #[arg(long, default_value = DEFAULT_STATE_DIR)]
        state_dir: PathBuf,
    },
    /// Run HTTP/1.1 LAN control server
    Serve {
        #[arg(long, default_value = "0.0.0.0:1235")]
        listen: String,
        #[arg(long, default_value = DEFAULT_WS_URL)]
        ws: String,
        #[arg(long, default_value = DEFAULT_STATE_DIR)]
        state_dir: PathBuf,
        #[arg(long, default_value_t = 45)]
        timeout: u64,
        /// Directory for dynamic LED scripts, overrides, and runtime.json (env: ENGRAM_LED_DIR, default: <state-dir>/led)
        #[arg(long)]
        led_dir: Option<PathBuf>,
        /// UDP destination for Pulsar LED frame packets (env: ENGRAM_LED_UDP, default: 127.0.0.1:16053)
        #[arg(long)]
        led_udp: Option<String>,
    },
}

fn ensure_alsa_config_env(state_dir: &std::path::Path) {
    if std::env::var_os("ALSA_CONFIG_PATH").is_none() {
        let asound_path = state_dir.join("asound.conf");
        if asound_path.exists() {
            std::env::set_var("ALSA_CONFIG_PATH", &asound_path);
        }
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Calibrate {
            ws: ws_url,
            state_dir,
            timeout,
            preset,
        } => {
            ensure_alsa_config_env(&state_dir);
            let opts = CalibrateOptions {
                ws_url: ws_url.clone(),
                state_dir: state_dir.clone(),
                timeout_secs: timeout,
                preset,
            };
            match run_calibration(&opts) {
                Ok(st) => {
                    let cam_state = ws::get_state(&ws_url).ok();
                    let resp = StatusResponse::from_state(&st, false, cam_state);
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                    Ok(())
                }
                Err(e) => {
                    if let Ok(mut prev) = load_state(&state_dir) {
                        prev.last_error = Some(e.to_string());
                        let _ = save_state(&state_dir, &prev);
                    }
                    Err(e)
                }
            }
        }
        Commands::Toggle {
            enabled,
            ws: ws_url,
            state_dir,
        } => {
            let mut st = load_state(&state_dir)?;
            if !st.is_calibrated() {
                bail!("device is not calibrated yet");
            }
            st.enabled = enabled;
            let target_yaml = st.active_yaml(false);
            ws::set_config(&ws_url, &target_yaml)?;
            sync_configs(&state_dir, &st)?;
            let cam_state = ws::get_state(&ws_url).ok();
            let resp = StatusResponse::from_state(&st, false, cam_state);
            println!("{}", serde_json::to_string_pretty(&resp)?);
            Ok(())
        }
        Commands::Leveling {
            leveling,
            ws: ws_url,
            state_dir,
        } => {
            if leveling > MAX_LOUDNESS_LEVELING {
                bail!("leveling must be in 0..={MAX_LOUDNESS_LEVELING}");
            }
            let mut st = load_state(&state_dir)?;
            st.loudness_leveling = leveling;
            let target_yaml = st.active_yaml(false);
            ws::set_config(&ws_url, &target_yaml)?;
            sync_configs(&state_dir, &st)?;
            let cam_state = ws::get_state(&ws_url).ok();
            let resp = StatusResponse::from_state(&st, false, cam_state);
            println!("{}", serde_json::to_string_pretty(&resp)?);
            Ok(())
        }
        Commands::Status {
            ws: ws_url,
            state_dir,
        } => {
            let st = load_state(&state_dir)?;
            let cam_state = ws::get_state(&ws_url).ok();
            let resp = StatusResponse::from_state(&st, false, cam_state);
            println!("{}", serde_json::to_string_pretty(&resp)?);
            Ok(())
        }
        Commands::SyncConfig { state_dir } => {
            cleanup_stale_lease(&state_dir);
            let st = load_state(&state_dir)?;
            sync_configs(&state_dir, &st)?;
            Ok(())
        }
        Commands::Serve {
            listen,
            ws: ws_url,
            state_dir,
            timeout,
            led_dir,
            led_udp,
        } => {
            ensure_alsa_config_env(&state_dir);
            cleanup_stale_lease(&state_dir);
            let st = load_state(&state_dir)?;
            sync_configs(&state_dir, &st)?;
            let resolved_led_dir = led_dir
                .or_else(|| std::env::var_os("ENGRAM_LED_DIR").map(PathBuf::from))
                .unwrap_or_else(|| state_dir.join("led"));
            let resolved_led_udp = led_udp
                .or_else(|| std::env::var("ENGRAM_LED_UDP").ok())
                .unwrap_or_else(|| led_engine::DEFAULT_LED_UDP.to_string());
            server::run_server(
                &listen,
                ws_url,
                state_dir,
                timeout,
                resolved_led_dir,
                resolved_led_udp,
            )
        }
    }
}
