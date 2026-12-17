use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub t3_bin: PathBuf,
    pub cmd_timeout: Duration,
    pub default_project: Option<String>,
}

impl BridgeConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let host = env_or("T3_BRIDGE_HOST", "0.0.0.0");
        let port = std::env::var("T3_BRIDGE_PORT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().parse::<u16>())
            .transpose()?
            .unwrap_or(18100);
        let token = std::env::var("T3_BRIDGE_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();

        if !is_loopback_host(&host) && token.is_empty() {
            anyhow::bail!(
                "T3_BRIDGE_TOKEN is required when binding T3_BRIDGE_HOST={host} on a non-loopback address"
            );
        }

        let t3_bin = resolve_t3_bin(
            std::env::var("T3_CLI_BIN")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .as_deref(),
        );

        let timeout_sec = std::env::var("T3_BRIDGE_CMD_TIMEOUT_SEC")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().parse::<u64>())
            .transpose()?
            .unwrap_or(25)
            .clamp(2, 120);

        let default_project = std::env::var("T3_DEFAULT_PROJECT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Ok(Self {
            host,
            port,
            token,
            t3_bin,
            cmd_timeout: Duration::from_secs(timeout_sec),
            default_project,
        })
    }
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn resolve_t3_bin(explicit: Option<&str>) -> PathBuf {
    if let Some(p) = explicit {
        return PathBuf::from(p.trim());
    }
    if let Ok(home) = std::env::var("HOME") {
        let local_bin = PathBuf::from(&home).join(".local/bin/t3");
        if local_bin.is_file() {
            return local_bin;
        }
        let t3_bin = PathBuf::from(&home).join(".t3/bin/t3");
        if t3_bin.is_file() {
            return t3_bin;
        }
    }
    PathBuf::from("t3")
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_detection_works() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("192.168.1.10"));
    }
}
