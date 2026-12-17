use std::net::SocketAddr;
use std::sync::Arc;

use engram_t3_bridge::config::BridgeConfig;
use engram_t3_bridge::routes::{build_router, AppState};
use engram_t3_bridge::t3_cli::RealT3Runner;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = BridgeConfig::from_env()?;
    let runner = Arc::new(RealT3Runner::new(cfg.t3_bin.clone(), cfg.cmd_timeout));
    let state = AppState::new(runner, cfg.token.clone(), cfg.default_project.clone());
    let app = build_router(state);

    let addr: SocketAddr = format!("{}:{}", cfg.host, cfg.port).parse()?;
    tracing::info!(
        "engram-t3-bridge listening on {} (t3={})",
        addr,
        cfg.t3_bin.display()
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
