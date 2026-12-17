use std::net::SocketAddr;
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use engram_media_mcp::ma_client::MediaServiceClient;
use engram_media_mcp::MediaMcpServer;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Transport {
    Stdio,
    Http,
}

#[derive(Debug, Parser)]
#[command(name = "engram-media-mcp", about = "ENGRAM Media MCP server")]
struct Cli {
    #[arg(long, value_enum, default_value_t = Transport::Stdio)]
    transport: Transport,
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8097)]
    port: u16,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let client = Arc::new(MediaServiceClient::from_env()?);
    let server = MediaMcpServer::new(client);

    match cli.transport {
        Transport::Stdio => server.run_stdio().await,
        Transport::Http => {
            let addr: SocketAddr = format!("{}:{}", cli.host, cli.port).parse()?;
            let listener = TcpListener::bind(addr).await?;
            axum::serve(listener, server.build_http_router()).await?;
            Ok(())
        }
    }
}
