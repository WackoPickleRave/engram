use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

#[derive(Debug)]
pub struct T3ExecError {
    pub kind: T3ErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum T3ErrorKind {
    NotRunning,
    Timeout,
    CommandFailed,
    InvalidOutput,
}

impl std::fmt::Display for T3ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for T3ExecError {}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait T3Runner: Send + Sync {
    fn run_json<'a>(
        &'a self,
        args: &'a [String],
        stdin_data: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Value, T3ExecError>>;
}

#[derive(Debug, Clone)]
pub struct RealT3Runner {
    bin_path: PathBuf,
    timeout: Duration,
}

impl RealT3Runner {
    pub fn new(bin_path: PathBuf, timeout: Duration) -> Self {
        Self { bin_path, timeout }
    }
}

impl T3Runner for RealT3Runner {
    fn run_json<'a>(
        &'a self,
        args: &'a [String],
        stdin_data: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Value, T3ExecError>> {
        Box::pin(async move {
            let mut cmd = Command::new(&self.bin_path);
            cmd.args(args);
            if stdin_data.is_some() {
                cmd.stdin(Stdio::piped());
            } else {
                cmd.stdin(Stdio::null());
            }
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());
            cmd.kill_on_drop(true);

            let mut child = cmd.spawn().map_err(|err| T3ExecError {
                kind: T3ErrorKind::CommandFailed,
                message: format!("failed to spawn t3 CLI ({}): {err}", self.bin_path.display()),
            })?;

            if let Some(input) = stdin_data {
                if let Some(mut stdin) = child.stdin.take() {
                    stdin
                        .write_all(input.as_bytes())
                        .await
                        .map_err(|err| T3ExecError {
                            kind: T3ErrorKind::CommandFailed,
                            message: format!("failed to write stdin to t3 CLI: {err}"),
                        })?;
                    let _ = stdin.shutdown().await;
                }
            }

            let output = tokio::time::timeout(self.timeout, child.wait_with_output())
                .await
                .map_err(|_| T3ExecError {
                    kind: T3ErrorKind::Timeout,
                    message: format!("t3 CLI timed out after {}s", self.timeout.as_secs()),
                })?
                .map_err(|err| T3ExecError {
                    kind: T3ErrorKind::CommandFailed,
                    message: format!("t3 CLI wait failed: {err}"),
                })?;

            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();

            if let Ok(json_val) = serde_json::from_str::<Value>(&stdout) {
                if !output.status.success() {
                    let err_msg = json_val
                        .pointer("/error/message")
                        .or_else(|| json_val.get("error"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("t3 command failed");
                    let kind = if is_t3_not_running_text(err_msg) {
                        T3ErrorKind::NotRunning
                    } else {
                        T3ErrorKind::CommandFailed
                    };
                    return Err(T3ExecError {
                        kind,
                        message: err_msg.to_string(),
                    });
                }
                return Ok(json_val);
            }

            if !output.status.success() {
                let combined = if stderr.is_empty() { stdout } else { stderr };
                let kind = if is_t3_not_running_text(&combined) {
                    T3ErrorKind::NotRunning
                } else {
                    T3ErrorKind::CommandFailed
                };
                return Err(T3ExecError {
                    kind,
                    message: if combined.is_empty() {
                        format!("t3 exited with status {}", output.status)
                    } else {
                        combined
                    },
                });
            }

            if stdout.is_empty() {
                return Ok(serde_json::json!({ "ok": true }));
            }

            Err(T3ExecError {
                kind: T3ErrorKind::InvalidOutput,
                message: "t3 CLI did not emit valid JSON".to_string(),
            })
        })
    }
}

pub fn is_t3_not_running_text(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("not running")
        || lower.contains("no running server")
        || lower.contains("connection refused")
        || lower.contains("econnrefused")
        || lower.contains("connect enoent")
        || lower.contains("server is not running")
}
