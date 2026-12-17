use std::time::Duration;

use reqwest::Client;
use serde_json::{json, Value};

struct Config {
    bridge_url: String,
    bridge_token: String,
    core_url: String,
    admin_token: String,
    connect_timeout_ms: u64,
    request_timeout_ms: u64,
}

impl Config {
    fn from_env() -> Self {
        let bridge_url = std::env::var("T3_BRIDGE_URL")
            .unwrap_or_else(|_| "http://host.docker.internal:18100".to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();
        let bridge_token = std::env::var("T3_BRIDGE_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();
        let core_url = std::env::var("ENGRAM_CORE_INTERNAL_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8080".to_string())
            .trim()
            .trim_end_matches('/')
            .to_string();
        let admin_token = std::env::var("ENGRAM_ADMIN_TOKEN")
            .unwrap_or_default()
            .trim()
            .to_string();
        let connect_timeout_ms = std::env::var("T3_BRIDGE_CONNECT_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(2500);
        let request_timeout_ms = std::env::var("T3_BRIDGE_REQUEST_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(30000);
        Self {
            bridge_url,
            bridge_token,
            core_url,
            admin_token,
            connect_timeout_ms,
            request_timeout_ms,
        }
    }
}

fn print_usage() {
    eprintln!(
        "Usage: engram-t3 <command> [options]

Commands:
  status
  threads [--project <id|path>]
  show <thread_id> [--messages <N>]
  start [--project <id|path>] --message <text> [--title <t>] [--worktree <ref>] [--branch <b>] [--provider <p>] [--model <m>] [--wait] [--no-watch]
  send <thread_id> --message <text> [--wait] [--no-watch]
  workflows
  workflow-questions
  workflow-show <run_id>
  workflow-cancel <run_id>"
    );
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print_usage();
        std::process::exit(if args.is_empty() { 2 } else { 0 });
    }

    let cfg = Config::from_env();
    let http = Client::builder()
        .connect_timeout(Duration::from_millis(cfg.connect_timeout_ms))
        .timeout(Duration::from_millis(cfg.request_timeout_ms))
        .build()
        .unwrap_or_else(|_| Client::new());

    let cmd = args[0].as_str();
    let rest = &args[1..];

    let result = match cmd {
        "status" => get_json(&http, &cfg, "/api/t3/status", &[]).await,
        "threads" => {
            let project = flag_val(rest, "--project");
            let mut q = Vec::new();
            if let Some(p) = project {
                q.push(("project", p));
            }
            get_json(&http, &cfg, "/api/t3/threads", &q).await
        }
        "show" => {
            let Some(id) = first_positional(rest) else {
                eprintln!("error: missing <thread_id>");
                std::process::exit(2);
            };
            let mut q = Vec::new();
            if let Some(m) = flag_val(rest, "--messages") {
                q.push(("messages", m));
            }
            get_json(&http, &cfg, &format!("/api/t3/threads/{id}"), &q).await
        }
        "start" => {
            let Some(message) = flag_val(rest, "--message") else {
                eprintln!("error: missing --message <text>");
                std::process::exit(2);
            };
            let wait = has_flag(rest, "--wait");
            let no_watch = has_flag(rest, "--no-watch");
            let title = flag_val(rest, "--title");
            let body = json!({
                "project": flag_val(rest, "--project"),
                "message": message,
                "title": title,
                "generate_title": has_flag(rest, "--generate-title"),
                "provider": flag_val(rest, "--provider"),
                "model": flag_val(rest, "--model"),
                "worktree": flag_val(rest, "--worktree"),
                "branch": flag_val(rest, "--branch"),
                "wait": wait,
            });
            let res = post_json(&http, &cfg, "/api/t3/threads/start", body).await;
            if !wait && !no_watch {
                if let Ok(ref val) = res {
                    maybe_register_watch(&http, &cfg, val, title.as_deref().unwrap_or(&message))
                        .await;
                }
            }
            res
        }
        "send" => {
            let Some(id) = first_positional(rest) else {
                eprintln!("error: missing <thread_id>");
                std::process::exit(2);
            };
            let Some(message) = flag_val(rest, "--message") else {
                eprintln!("error: missing --message <text>");
                std::process::exit(2);
            };
            let wait = has_flag(rest, "--wait");
            let no_watch = has_flag(rest, "--no-watch");
            let body = json!({
                "message": message,
                "wait": wait,
            });
            let res = post_json(&http, &cfg, &format!("/api/t3/threads/{id}/send"), body).await;
            if !wait && !no_watch {
                if let Ok(ref val) = res {
                    register_watch_for_thread(&http, &cfg, &id, val, &message).await;
                }
            }
            res
        }
        "workflows" => get_json(&http, &cfg, "/api/t3/workflows", &[]).await,
        "workflow-questions" => get_json(&http, &cfg, "/api/t3/workflows/questions", &[]).await,
        "workflow-show" => {
            let Some(id) = first_positional(rest) else {
                eprintln!("error: missing <run_id>");
                std::process::exit(2);
            };
            get_json(&http, &cfg, &format!("/api/t3/workflows/{id}"), &[]).await
        }
        "workflow-cancel" => {
            let Some(id) = first_positional(rest) else {
                eprintln!("error: missing <run_id>");
                std::process::exit(2);
            };
            post_json(&http, &cfg, &format!("/api/t3/workflows/{id}/cancel"), json!({})).await
        }
        _ => {
            eprintln!("error: unknown command '{cmd}'");
            print_usage();
            std::process::exit(2);
        }
    };

    match result {
        Ok(val) => {
            println!("{}", serde_json::to_string_pretty(&val).unwrap_or_default());
        }
        Err(err_val) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&err_val).unwrap_or_default()
            );
            std::process::exit(1);
        }
    }
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn flag_val(args: &[String], name: &str) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == name {
            return iter.next().cloned();
        }
        if let Some(v) = arg.strip_prefix(&format!("{name}=")) {
            return Some(v.to_string());
        }
    }
    None
}

fn first_positional(args: &[String]) -> Option<String> {
    let mut skip_next = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg.starts_with("--") {
            if !arg.contains('=')
                && !matches!(arg.as_str(), "--wait" | "--no-watch" | "--generate-title")
            {
                skip_next = true;
            }
            continue;
        }
        return Some(arg.clone());
    }
    None
}

async fn get_json(
    http: &Client,
    cfg: &Config,
    path: &str,
    query: &[(&str, String)],
) -> Result<Value, Value> {
    let url = format!("{}{}", cfg.bridge_url, path);
    let mut req = http.get(&url);
    if !cfg.bridge_token.is_empty() {
        req = req.bearer_auth(&cfg.bridge_token);
    }
    if !query.is_empty() {
        req = req.query(query);
    }
    send_request(req).await
}

async fn post_json(http: &Client, cfg: &Config, path: &str, body: Value) -> Result<Value, Value> {
    let url = format!("{}{}", cfg.bridge_url, path);
    let mut req = http.post(&url).json(&body);
    if !cfg.bridge_token.is_empty() {
        req = req.bearer_auth(&cfg.bridge_token);
    }
    send_request(req).await
}

async fn send_request(req: reqwest::RequestBuilder) -> Result<Value, Value> {
    let resp = match req.send().await {
        Ok(r) => r,
        Err(err) => {
            return Err(json!({
                "ok": false,
                "online": false,
                "reason": "bridge_unreachable",
                "error": format!("failed to reach engram-t3-bridge: {err}"),
            }));
        }
    };
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let parsed = serde_json::from_str::<Value>(&text)
        .unwrap_or_else(|_| json!({ "ok": status.is_success(), "raw": text }));
    if status.is_success() {
        Ok(parsed)
    } else {
        Err(parsed)
    }
}

async fn maybe_register_watch(http: &Client, cfg: &Config, resp: &Value, subject: &str) {
    let thread_id = resp
        .pointer("/data/threadId")
        .or_else(|| resp.pointer("/data/id"))
        .or_else(|| resp.get("threadId"))
        .and_then(|v| v.as_str());
    if let Some(tid) = thread_id {
        register_watch_for_thread(http, cfg, tid, resp, subject).await;
    }
}

async fn register_watch_for_thread(
    http: &Client,
    cfg: &Config,
    thread_id: &str,
    resp: &Value,
    subject: &str,
) {
    let run_id = resp
        .pointer("/data/runId")
        .or_else(|| resp.pointer("/data/latestRunId"))
        .and_then(|v| v.as_str());
    let title = resp
        .pointer("/data/title")
        .and_then(|v| v.as_str())
        .unwrap_or(subject);
    let url = format!("{}/internal/t3/watch", cfg.core_url);
    let mut req = http.post(&url).json(&json!({
        "thread_id": thread_id,
        "run_id": run_id,
        "subject": title,
    }));
    if !cfg.admin_token.is_empty() {
        req = req.bearer_auth(&cfg.admin_token);
    }
    let _ = req.send().await;
}
