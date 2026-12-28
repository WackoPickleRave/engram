use crate::calibrate::{run_calibration, CalibrateOptions};
use crate::dsp::MAX_LOUDNESS_LEVELING;
use crate::led_engine::{LedEngine, LedError, RuntimeUpdateRequest};
use crate::state::{load_state, save_state, sync_configs, StatusResponse, DEFAULT_PRESET};
use crate::ws;
use anyhow::Result;
use serde::Deserialize;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_FB0_PATH: &str = "/dev/fb0";
const FB0_PIXEL_COUNT: usize = 89;
const FB0_FRAME_BYTES: usize = FB0_PIXEL_COUNT * 4; // 356
const LED_COUNT: usize = 88;
const LED_PACKED_BYTES: usize = LED_COUNT * 3; // 264
const MAX_LED_STREAM_CLIENTS: usize = 4;
const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const DUCKING_BYPASS_TTL: Duration = Duration::from_secs(90);

struct DuckingBypassState {
    deadline: Mutex<Option<Instant>>,
    cv: Condvar,
}

impl DuckingBypassState {
    fn new() -> Self {
        Self {
            deadline: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn set_active(&self, active: bool) {
        let mut g = self.deadline.lock().unwrap_or_else(|e| e.into_inner());
        *g = if active {
            Some(Instant::now() + DUCKING_BYPASS_TTL)
        } else {
            None
        };
        self.cv.notify_one();
    }

    fn is_active(&self) -> bool {
        let g = self.deadline.lock().unwrap_or_else(|e| e.into_inner());
        g.is_some_and(|d| d > Instant::now())
    }
}

#[derive(Clone)]
struct ServerState {
    ws_url: String,
    state_dir: PathBuf,
    timeout_secs: u64,
    fb0_path: PathBuf,
    heartbeat_interval: Duration,
    led_stream_clients: Arc<AtomicUsize>,
    calibrating: Arc<AtomicBool>,
    ducking_bypass: Arc<DuckingBypassState>,
    op_lock: Arc<Mutex<()>>,
    led_engine: LedEngine,
}

#[derive(Deserialize)]
struct ToggleRequest {
    enabled: bool,
}

#[derive(Deserialize)]
struct LevelingRequest {
    leveling: u8,
}

#[derive(Deserialize)]
struct DuckRequest {
    active: bool,
}

fn spawn_ducking_reaper(st: ServerState) {
    thread::spawn(move || loop {
        {
            let mut g = st
                .ducking_bypass
                .deadline
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            loop {
                match *g {
                    None => {
                        g = st
                            .ducking_bypass
                            .cv
                            .wait(g)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    Some(deadline) => {
                        let now = Instant::now();
                        if deadline <= now {
                            *g = None;
                            break;
                        }
                        let (next_g, _) = st
                            .ducking_bypass
                            .cv
                            .wait_timeout(g, deadline.saturating_duration_since(now))
                            .unwrap_or_else(|e| e.into_inner());
                        g = next_g;
                    }
                }
            }
        }
        // TTL expired: restore normal active CamillaDSP config if not calibrating.
        if st.calibrating.load(Ordering::SeqCst) {
            continue;
        }
        let _guard = st.op_lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.calibrating.load(Ordering::SeqCst) || st.ducking_bypass.is_active() {
            continue;
        }
        if let Ok(state) = load_state(&st.state_dir) {
            if state.effective_leveling() > 0 {
                let target_yaml = state.active_yaml(false);
                let _ = ws::set_config(&st.ws_url, &target_yaml);
            }
        }
    });
}

fn pack_fb0_frame(raw: &[u8; FB0_FRAME_BYTES]) -> [u8; LED_PACKED_BYTES] {
    let mut out = [0u8; LED_PACKED_BYTES];
    for i in 0..LED_COUNT {
        let src = i * 4;
        let dst = i * 3;
        out[dst] = raw[src];
        out[dst + 1] = raw[src + 1];
        out[dst + 2] = raw[src + 2];
    }
    out
}

fn read_fb0_packed(file: &File) -> std::io::Result<[u8; LED_PACKED_BYTES]> {
    let mut raw = [0u8; FB0_FRAME_BYTES];
    file.read_exact_at(&mut raw, 0)?;
    Ok(pack_fb0_frame(&raw))
}

fn open_and_read_fb0(path: &Path) -> std::io::Result<(File, [u8; LED_PACKED_BYTES])> {
    let file = File::open(path)?;
    let frame = read_fb0_packed(&file)?;
    Ok((file, frame))
}

fn parse_fps_query(path: &str) -> u64 {
    let Some((_, query)) = path.split_once('?') else {
        return 20;
    };
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "fps" {
                if let Ok(parsed) = v.parse::<u64>() {
                    return parsed.clamp(5, 30);
                }
            }
        }
    }
    20
}

fn write_chunk(stream: &mut TcpStream, payload: &[u8]) -> std::io::Result<()> {
    // 264-byte frame ("108\r\n" + 264 + "\r\n" = 271 bytes) fits in a single stack buffer
    // so TCP_NODELAY emits each chunk in one segment.
    let mut buf = [0u8; 5 + LED_PACKED_BYTES + 2];
    if payload.len() <= LED_PACKED_BYTES {
        let header = format!("{:x}\r\n", payload.len());
        let hlen = header.len();
        buf[..hlen].copy_from_slice(header.as_bytes());
        buf[hlen..hlen + payload.len()].copy_from_slice(payload);
        buf[hlen + payload.len()..hlen + payload.len() + 2].copy_from_slice(b"\r\n");
        stream.write_all(&buf[..hlen + payload.len() + 2])
    } else {
        let header = format!("{:x}\r\n", payload.len());
        stream.write_all(header.as_bytes())?;
        stream.write_all(payload)?;
        stream.write_all(b"\r\n")
    }
}

struct LedStreamGuard(Arc<AtomicUsize>);

impl LedStreamGuard {
    fn try_acquire(counter: &Arc<AtomicUsize>) -> Option<Self> {
        counter
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |curr| {
                if curr < MAX_LED_STREAM_CLIENTS {
                    Some(curr + 1)
                } else {
                    None
                }
            })
            .ok()
            .map(|_| Self(Arc::clone(counter)))
    }
}

impl Drop for LedStreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn handle_led_frame(stream: &mut TcpStream, st: &ServerState) {
    let Ok((_file, frame)) = open_and_read_fb0(&st.fb0_path) else {
        send_json(
            stream,
            503,
            "Service Unavailable",
            &error_json("fb0 unavailable"),
        );
        return;
    };
    let headers = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {LED_PACKED_BYTES}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n"
    );
    if stream.write_all(headers.as_bytes()).is_ok() {
        let _ = stream.write_all(&frame);
    }
}

/// Waits for `interval` while monitoring `stream` for peer disconnect (EOF/HUP/ERR).
/// Returns `true` if the interval elapsed with the peer still connected, `false` on disconnect.
fn wait_interval_or_disconnect(stream: &TcpStream, interval: Duration) -> bool {
    let fd = stream.as_raw_fd();
    let deadline = Instant::now() + interval;

    #[cfg(target_os = "linux")]
    let events = libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    let events = libc::POLLIN | libc::POLLHUP | libc::POLLERR;

    #[cfg(target_os = "linux")]
    let fatal_mask = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL | libc::POLLRDHUP;
    #[cfg(not(target_os = "linux"))]
    let fatal_mask = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;

    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return true;
        }
        let timeout_ms = (rem.as_millis().min(i32::MAX as u128) as libc::c_int).max(1);
        let mut pfd = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc == 0 {
            return true;
        }
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }

        if (pfd.revents & fatal_mask) != 0 {
            return false;
        }

        if (pfd.revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 64];
            let n = unsafe {
                libc::recv(
                    fd,
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if n == 0 {
                return false;
            }
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::Interrupted
                {
                    continue;
                }
                return false;
            }
            // Drain unread bytes so POLLIN does not busy-spin.
            loop {
                let drained = unsafe {
                    libc::recv(
                        fd,
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if drained == 0 {
                    return false;
                }
                if drained < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::WouldBlock {
                        break;
                    }
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return false;
                }
            }
        }
    }
}

fn handle_led_stream(stream: &mut TcpStream, st: &ServerState, full_path: &str) {
    let Some(_guard) = LedStreamGuard::try_acquire(&st.led_stream_clients) else {
        send_json(
            stream,
            429,
            "Too Many Requests",
            &error_json("too many led stream clients"),
        );
        return;
    };

    let Ok((file, initial_frame)) = open_and_read_fb0(&st.fb0_path) else {
        send_json(
            stream,
            503,
            "Service Unavailable",
            &error_json("fb0 unavailable"),
        );
        return;
    };

    let _ = stream.set_nodelay(true);
    let headers = "HTTP/1.1 200 OK\r\n\
                   Content-Type: application/octet-stream\r\n\
                   Transfer-Encoding: chunked\r\n\
                   Cache-Control: no-store\r\n\
                   Connection: close\r\n\r\n";
    if stream.write_all(headers.as_bytes()).is_err() {
        return;
    }

    if write_chunk(stream, &initial_frame).is_err() {
        return;
    }

    let fps = parse_fps_query(full_path);
    let frame_interval = Duration::from_nanos(1_000_000_000 / fps);
    let mut prev_frame = initial_frame;
    let mut last_send = Instant::now();

    loop {
        if !wait_interval_or_disconnect(stream, frame_interval) {
            break;
        }
        let Ok(curr_frame) = read_fb0_packed(&file) else {
            break;
        };
        if curr_frame != prev_frame {
            if write_chunk(stream, &curr_frame).is_err() {
                break;
            }
            prev_frame = curr_frame;
            last_send = Instant::now();
        } else if last_send.elapsed() >= st.heartbeat_interval {
            if write_chunk(stream, &[0u8]).is_err() {
                break;
            }
            last_send = Instant::now();
        }
    }
}

fn send_json(stream: &mut TcpStream, status_code: u16, status_text: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status_code} {status_text}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
}

fn error_json(msg: &str) -> String {
    serde_json::json!({ "error": msg }).to_string()
}

const MAX_HTTP_BODY_BYTES: usize = 65536;

enum HttpReadError {
    PayloadTooLarge,
    Io,
}

struct HttpRequest {
    method: String,
    path: String,
    content_type: String,
    body: Vec<u8>,
}

fn read_http_request(stream: &mut TcpStream) -> std::result::Result<HttpRequest, HttpReadError> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|_| HttpReadError::Io)?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).map_err(|_| HttpReadError::Io)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    let mut content_len: usize = 0;
    let mut content_type = String::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|_| HttpReadError::Io)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().unwrap_or(0);
            } else if k.trim().eq_ignore_ascii_case("content-type") {
                content_type = v.trim().to_ascii_lowercase();
            }
        }
    }

    if content_len > MAX_HTTP_BODY_BYTES {
        return Err(HttpReadError::PayloadTooLarge);
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body).map_err(|_| HttpReadError::Io)?;
    }
    Ok(HttpRequest {
        method,
        path,
        content_type,
        body,
    })
}

fn send_led_error(stream: &mut TcpStream, err: LedError) {
    let (code, text) = match &err {
        LedError::BadRequest(_) => (400, "Bad Request"),
        LedError::NotFound(_) => (404, "Not Found"),
        LedError::Conflict(_) => (409, "Conflict"),
        LedError::Internal(_) => (500, "Internal Server Error"),
    };
    send_json(stream, code, text, &error_json(&err.to_string()));
}

#[derive(Deserialize)]
struct PutEffectJsonBody {
    source: String,
}

fn handle_client(mut stream: TcpStream, st: ServerState) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let req = match read_http_request(&mut stream) {
        Ok(r) => r,
        Err(HttpReadError::PayloadTooLarge) => {
            send_json(
                &mut stream,
                413,
                "Payload Too Large",
                &error_json("request body exceeds 65536 byte limit"),
            );
            return;
        }
        Err(HttpReadError::Io) => return,
    };
    let HttpRequest {
        method,
        path,
        content_type,
        body,
    } = req;
    let clean_path = path.split('?').next().unwrap_or(&path);

    match (method.as_str(), clean_path) {
        ("GET", "/status") => {
            let state = match load_state(&st.state_dir) {
                Ok(s) => s,
                Err(e) => {
                    send_json(&mut stream, 500, "Internal Server Error", &error_json(&e.to_string()));
                    return;
                }
            };
            let cam_state = ws::get_state(&st.ws_url).ok();
            let resp = StatusResponse::from_state(
                &state,
                st.calibrating.load(Ordering::SeqCst),
                cam_state,
            );
            let json = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
            send_json(&mut stream, 200, "OK", &json);
        }
        ("POST", "/toggle") => {
            if st.calibrating.load(Ordering::SeqCst) {
                send_json(&mut stream, 409, "Conflict", &error_json("calibration in progress"));
                return;
            }
            let Ok(req) = serde_json::from_slice::<ToggleRequest>(&body) else {
                send_json(&mut stream, 400, "Bad Request", &error_json("expected JSON {\"enabled\": bool}"));
                return;
            };
            let _guard = st.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.calibrating.load(Ordering::SeqCst) {
                send_json(&mut stream, 409, "Conflict", &error_json("calibration in progress"));
                return;
            }
            let mut state = match load_state(&st.state_dir) {
                Ok(s) => s,
                Err(e) => {
                    send_json(&mut stream, 500, "Internal Server Error", &error_json(&e.to_string()));
                    return;
                }
            };
            if !state.is_calibrated() {
                send_json(&mut stream, 400, "Bad Request", &error_json("device is not calibrated yet"));
                return;
            }
            st.ducking_bypass.set_active(false);
            state.enabled = req.enabled;
            let target_yaml = state.active_yaml(false);
            if let Err(e) = ws::set_config(&st.ws_url, &target_yaml) {
                send_json(&mut stream, 502, "Bad Gateway", &error_json(&e.to_string()));
                return;
            }
            if let Err(e) = sync_configs(&st.state_dir, &state) {
                send_json(&mut stream, 500, "Internal Server Error", &error_json(&e.to_string()));
                return;
            }
            let cam_state = ws::get_state(&st.ws_url).ok();
            let resp = StatusResponse::from_state(&state, false, cam_state);
            let json = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
            send_json(&mut stream, 200, "OK", &json);
        }
        ("POST", "/leveling") => {
            if st.calibrating.load(Ordering::SeqCst) {
                send_json(&mut stream, 409, "Conflict", &error_json("calibration in progress"));
                return;
            }
            let Ok(req) = serde_json::from_slice::<LevelingRequest>(&body) else {
                send_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &error_json("expected JSON {\"leveling\": 0..100}"),
                );
                return;
            };
            if req.leveling > MAX_LOUDNESS_LEVELING {
                send_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &error_json("leveling must be between 0 and 100"),
                );
                return;
            }
            let _guard = st.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.calibrating.load(Ordering::SeqCst) {
                send_json(&mut stream, 409, "Conflict", &error_json("calibration in progress"));
                return;
            }
            let mut state = match load_state(&st.state_dir) {
                Ok(s) => s,
                Err(e) => {
                    send_json(&mut stream, 500, "Internal Server Error", &error_json(&e.to_string()));
                    return;
                }
            };
            st.ducking_bypass.set_active(false);
            state.loudness_leveling = req.leveling;
            let target_yaml = state.active_yaml(false);
            if let Err(e) = ws::set_config(&st.ws_url, &target_yaml) {
                send_json(&mut stream, 502, "Bad Gateway", &error_json(&e.to_string()));
                return;
            }
            if let Err(e) = sync_configs(&st.state_dir, &state) {
                send_json(&mut stream, 500, "Internal Server Error", &error_json(&e.to_string()));
                return;
            }
            let cam_state = ws::get_state(&st.ws_url).ok();
            let resp = StatusResponse::from_state(&state, false, cam_state);
            let json = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
            send_json(&mut stream, 200, "OK", &json);
        }
        ("POST", "/duck") => {
            let Ok(req) = serde_json::from_slice::<DuckRequest>(&body) else {
                send_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &error_json("expected JSON {\"active\": bool}"),
                );
                return;
            };
            if st.calibrating.load(Ordering::SeqCst) {
                send_json(&mut stream, 200, "OK", r#"{"ok":true,"bypassed":false}"#);
                return;
            }
            let _guard = st.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            if st.calibrating.load(Ordering::SeqCst) {
                send_json(&mut stream, 200, "OK", r#"{"ok":true,"bypassed":false}"#);
                return;
            }
            let state = match load_state(&st.state_dir) {
                Ok(s) => s,
                Err(e) => {
                    send_json(&mut stream, 500, "Internal Server Error", &error_json(&e.to_string()));
                    return;
                }
            };
            if state.effective_leveling() == 0 {
                st.ducking_bypass.set_active(false);
                send_json(&mut stream, 200, "OK", r#"{"ok":true,"bypassed":false}"#);
                return;
            }
            let was_active = st.ducking_bypass.is_active();
            st.ducking_bypass.set_active(req.active);
            if was_active != req.active {
                let target_yaml = state.active_yaml(req.active);
                if let Err(e) = ws::set_config(&st.ws_url, &target_yaml) {
                    st.ducking_bypass.set_active(was_active);
                    send_json(&mut stream, 502, "Bad Gateway", &error_json(&e.to_string()));
                    return;
                }
            }
            let json = serde_json::json!({ "ok": true, "bypassed": req.active }).to_string();
            send_json(&mut stream, 200, "OK", &json);
        }
        ("POST", "/calibrate") => {
            if st
                .calibrating
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                send_json(&mut stream, 409, "Conflict", &error_json("calibration already in progress"));
                return;
            }

            struct ResetFlag(Arc<AtomicBool>);
            impl Drop for ResetFlag {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _reset = ResetFlag(st.calibrating.clone());
            let _guard = st.op_lock.lock().unwrap_or_else(|e| e.into_inner());
            st.ducking_bypass.set_active(false);

            let opts = CalibrateOptions {
                ws_url: st.ws_url.clone(),
                state_dir: st.state_dir.clone(),
                timeout_secs: st.timeout_secs,
                preset: DEFAULT_PRESET.to_string(),
            };
            match run_calibration(&opts) {
                Ok(new_state) => {
                    let cam_state = ws::get_state(&st.ws_url).ok();
                    let resp = StatusResponse::from_state(&new_state, false, cam_state);
                    let json = serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
                    send_json(&mut stream, 200, "OK", &json);
                }
                Err(e) => {
                    let msg = e.to_string();
                    if let Ok(mut prev) = load_state(&st.state_dir) {
                        prev.last_error = Some(msg.clone());
                        let _ = save_state(&st.state_dir, &prev);
                    }
                    let (code, text) = if msg.contains("timed out") {
                        (504, "Gateway Timeout")
                    } else {
                        (500, "Internal Server Error")
                    };
                    send_json(&mut stream, code, text, &error_json(&msg));
                }
            }
        }
        ("GET", "/led/frame") => {
            handle_led_frame(&mut stream, &st);
        }
        ("GET", "/led/stream") => {
            handle_led_stream(&mut stream, &st, &path);
        }
        ("GET", "/led/catalog") => {
            let catalog = st.led_engine.get_catalog();
            let json = serde_json::to_string(&catalog).unwrap_or_else(|_| "{}".to_string());
            send_json(&mut stream, 200, "OK", &json);
        }
        ("GET", "/led/runtime") => {
            let rt = st.led_engine.get_runtime();
            let json = serde_json::to_string(&rt).unwrap_or_else(|_| "{}".to_string());
            send_json(&mut stream, 200, "OK", &json);
        }
        ("POST", "/led/runtime") => {
            let Ok(req) = serde_json::from_slice::<RuntimeUpdateRequest>(&body) else {
                send_json(
                    &mut stream,
                    400,
                    "Bad Request",
                    &error_json("invalid JSON body for /led/runtime"),
                );
                return;
            };
            match st.led_engine.update_runtime(req) {
                Ok(rt) => {
                    let json = serde_json::to_string(&rt).unwrap_or_else(|_| "{}".to_string());
                    send_json(&mut stream, 200, "OK", &json);
                }
                Err(e) => send_led_error(&mut stream, e),
            }
        }
        (m, p) if p.starts_with("/led/effects/") => {
            let rest = &p["/led/effects/".len()..];
            if let Some(id) = rest.strip_suffix("/vars") {
                match m {
                    "PUT" => {
                        let Ok(patch) = serde_json::from_slice::<
                            serde_json::Map<String, serde_json::Value>,
                        >(&body) else {
                            send_json(
                                &mut stream,
                                400,
                                "Bad Request",
                                &error_json("expected JSON object of variable overrides"),
                            );
                            return;
                        };
                        match st.led_engine.put_effect_vars(id, patch) {
                            Ok(resp) => {
                                let json =
                                    serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
                                send_json(&mut stream, 200, "OK", &json);
                            }
                            Err(e) => send_led_error(&mut stream, e),
                        }
                    }
                    "DELETE" => match st.led_engine.delete_effect_vars(id) {
                        Ok(resp) => {
                            let json =
                                serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string());
                            send_json(&mut stream, 200, "OK", &json);
                        }
                        Err(e) => send_led_error(&mut stream, e),
                    },
                    _ => {
                        send_json(&mut stream, 405, "Method Not Allowed", &error_json("method not allowed"));
                    }
                }
            } else {
                let id = rest;
                match m {
                    "PUT" => {
                        let source = if content_type.starts_with("application/json") {
                            match serde_json::from_slice::<PutEffectJsonBody>(&body) {
                                Ok(parsed) => parsed.source,
                                Err(_) => {
                                    send_json(
                                        &mut stream,
                                        400,
                                        "Bad Request",
                                        &error_json("expected JSON {\"source\": \"...\"}"),
                                    );
                                    return;
                                }
                            }
                        } else {
                            match String::from_utf8(body) {
                                Ok(s) => s,
                                Err(_) => {
                                    send_json(
                                        &mut stream,
                                        400,
                                        "Bad Request",
                                        &error_json("effect source must be valid UTF-8"),
                                    );
                                    return;
                                }
                            }
                        };
                        match st.led_engine.put_custom_effect(id, source) {
                            Ok(entry) => {
                                let json = serde_json::to_string(&entry)
                                    .unwrap_or_else(|_| "{}".to_string());
                                send_json(&mut stream, 200, "OK", &json);
                            }
                            Err(e) => send_led_error(&mut stream, e),
                        }
                    }
                    "DELETE" => match st.led_engine.delete_custom_effect(id) {
                        Ok(rt) => {
                            let json = serde_json::json!({
                                "ok": true,
                                "deleted": id,
                                "runtime": rt,
                            })
                            .to_string();
                            send_json(&mut stream, 200, "OK", &json);
                        }
                        Err(e) => send_led_error(&mut stream, e),
                    },
                    _ => {
                        send_json(&mut stream, 405, "Method Not Allowed", &error_json("method not allowed"));
                    }
                }
            }
        }
        _ => {
            send_json(&mut stream, 404, "Not Found", &error_json("not found"));
        }
    }
}

pub fn run_server(
    listen_addr: &str,
    ws_url: String,
    state_dir: PathBuf,
    timeout_secs: u64,
    led_dir: PathBuf,
    led_udp: String,
) -> Result<()> {
    run_server_with_fb0(
        listen_addr,
        ws_url,
        state_dir,
        timeout_secs,
        PathBuf::from(DEFAULT_FB0_PATH),
        led_dir,
        led_udp,
    )
}

pub fn run_server_with_fb0(
    listen_addr: &str,
    ws_url: String,
    state_dir: PathBuf,
    timeout_secs: u64,
    fb0_path: PathBuf,
    led_dir: PathBuf,
    led_udp: String,
) -> Result<()> {
    let led_engine = LedEngine::start(led_dir, led_udp)?;
    let listener = TcpListener::bind(listen_addr)?;
    let st = ServerState {
        ws_url,
        state_dir,
        timeout_secs,
        fb0_path,
        heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
        led_stream_clients: Arc::new(AtomicUsize::new(0)),
        calibrating: Arc::new(AtomicBool::new(false)),
        ducking_bypass: Arc::new(DuckingBypassState::new()),
        op_lock: Arc::new(Mutex::new(())),
        led_engine,
    };
    spawn_ducking_reaper(st.clone());
    serve_listener(listener, st)
}

fn serve_listener(listener: TcpListener, st: ServerState) -> Result<()> {
    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let st_clone = st.clone();
                thread::spawn(move || handle_client(stream, st_clone));
            }
            Err(_) => thread::sleep(Duration::from_millis(50)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;

    fn temp_fb0_path(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "room_calibrator_test_{name}_{}_{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        p
    }

    fn make_raw_fb0(seed: u8) -> [u8; FB0_FRAME_BYTES] {
        let mut raw = [0u8; FB0_FRAME_BYTES];
        for i in 0..FB0_PIXEL_COUNT {
            raw[i * 4] = seed.wrapping_add(i as u8);
            raw[i * 4 + 1] = seed.wrapping_add((i * 2) as u8);
            raw[i * 4 + 2] = seed.wrapping_add((i * 3) as u8);
            raw[i * 4 + 3] = 0xAA; // alpha/padding byte ignored
        }
        raw
    }

    fn spawn_test_server_with_led_dir(
        fb0_path: PathBuf,
        led_dir: PathBuf,
        heartbeat_interval: Duration,
    ) -> (std::net::SocketAddr, LedEngine) {
        let led_engine =
            LedEngine::start(led_dir, crate::led_engine::DEFAULT_LED_UDP.to_string()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let st = ServerState {
            ws_url: "ws://127.0.0.1:1".to_string(),
            state_dir: std::env::temp_dir(),
            timeout_secs: 2,
            fb0_path,
            heartbeat_interval,
            led_stream_clients: Arc::new(AtomicUsize::new(0)),
            calibrating: Arc::new(AtomicBool::new(false)),
            ducking_bypass: Arc::new(DuckingBypassState::new()),
            op_lock: Arc::new(Mutex::new(())),
            led_engine: led_engine.clone(),
        };
        thread::spawn(move || {
            let _ = serve_listener(listener, st);
        });
        (addr, led_engine)
    }

    fn spawn_test_server(fb0_path: PathBuf, heartbeat_interval: Duration) -> std::net::SocketAddr {
        let led_dir = temp_fb0_path("led_dir");
        spawn_test_server_with_led_dir(fb0_path, led_dir, heartbeat_interval).0
    }

    fn read_http_head(reader: &mut BufReader<TcpStream>) -> (String, Vec<String>) {
        let mut status = String::new();
        reader.read_line(&mut status).unwrap();
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line == "\n" || line.is_empty() {
                break;
            }
            headers.push(line.trim_end().to_string());
        }
        (status, headers)
    }

    fn read_chunk(reader: &mut BufReader<TcpStream>) -> Vec<u8> {
        let mut size_line = String::new();
        reader.read_line(&mut size_line).unwrap();
        let size = usize::from_str_radix(size_line.trim(), 16).unwrap();
        let mut data = vec![0u8; size];
        reader.read_exact(&mut data).unwrap();
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).unwrap();
        assert_eq!(&crlf, b"\r\n");
        data
    }

    #[test]
    fn test_led_frame_packing_and_missing_fb0() {
        let fb0 = temp_fb0_path("frame");
        let addr = spawn_test_server(fb0.clone(), Duration::from_millis(80));

        // 1. Missing fb0 -> 503
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(b"GET /led/frame HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reader = BufReader::new(s);
        let (status, _) = read_http_head(&mut reader);
        assert!(status.starts_with("HTTP/1.1 503"), "got {status}");

        // 2. Valid 356-byte fb0 -> 264-byte packed frame, ignoring pixel 88 and 4th byte
        let raw = make_raw_fb0(10);
        std::fs::write(&fb0, raw).unwrap();

        let mut s2 = TcpStream::connect(addr).unwrap();
        s2.write_all(b"GET /led/frame HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reader2 = BufReader::new(s2);
        let (status2, headers2) = read_http_head(&mut reader2);
        assert!(status2.starts_with("HTTP/1.1 200"), "got {status2}");
        assert!(headers2.iter().any(|h| h.eq_ignore_ascii_case("content-length: 264")));

        let mut body = vec![0u8; LED_PACKED_BYTES];
        reader2.read_exact(&mut body).unwrap();
        for i in 0..LED_COUNT {
            assert_eq!(body[i * 3], raw[i * 4]);
            assert_eq!(body[i * 3 + 1], raw[i * 4 + 1]);
            assert_eq!(body[i * 3 + 2], raw[i * 4 + 2]);
        }

        let _ = std::fs::remove_file(&fb0);
    }

    #[test]
    fn test_led_stream_dedup_heartbeat_and_update() {
        let fb0 = temp_fb0_path("stream");
        let raw1 = make_raw_fb0(1);
        std::fs::write(&fb0, raw1).unwrap();

        let addr = spawn_test_server(fb0.clone(), Duration::from_millis(120));
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(b"GET /led/stream?fps=30 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reader = BufReader::new(s);
        let (status, headers) = read_http_head(&mut reader);
        assert!(status.starts_with("HTTP/1.1 200"), "got {status}");
        assert!(headers.iter().any(|h| h.eq_ignore_ascii_case("transfer-encoding: chunked")));

        // First chunk: 264 bytes matching raw1
        let c1 = read_chunk(&mut reader);
        assert_eq!(c1.len(), LED_PACKED_BYTES);
        assert_eq!(&c1[..], &pack_fb0_frame(&raw1)[..]);

        // Unchanged fb0 -> next chunk after ~120ms must be 1-byte heartbeat (no duplicate 264B frame)
        let c2 = read_chunk(&mut reader);
        assert_eq!(c2, vec![0u8]);

        // Update fb0 -> next chunk must be 264 bytes matching raw2
        let raw2 = make_raw_fb0(77);
        let f = OpenOptions::new().write(true).open(&fb0).unwrap();
        f.write_all_at(&raw2, 0).unwrap();

        let mut got_new = false;
        for _ in 0..5 {
            let chunk = read_chunk(&mut reader);
            if chunk.len() == LED_PACKED_BYTES {
                assert_eq!(&chunk[..], &pack_fb0_frame(&raw2)[..]);
                got_new = true;
                break;
            }
            assert_eq!(chunk, vec![0u8]);
        }
        assert!(got_new, "expected updated 264-byte frame chunk");

        drop(reader);
        let _ = std::fs::remove_file(&fb0);
    }

    #[test]
    fn test_led_stream_client_limit_and_slot_release() {
        let fb0 = temp_fb0_path("limit");
        std::fs::write(&fb0, make_raw_fb0(5)).unwrap();
        let addr = spawn_test_server(fb0.clone(), Duration::from_millis(80));

        let mut active = Vec::new();
        for _ in 0..MAX_LED_STREAM_CLIENTS {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"GET /led/stream?fps=10 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut reader = BufReader::new(s);
            let (status, _) = read_http_head(&mut reader);
            assert!(status.starts_with("HTTP/1.1 200"), "got {status}");
            let first = read_chunk(&mut reader);
            assert_eq!(first.len(), LED_PACKED_BYTES);
            active.push(reader);
        }

        // 5th client must get 429 Too Many Requests
        let mut s5 = TcpStream::connect(addr).unwrap();
        s5.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s5.write_all(b"GET /led/stream?fps=10 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reader5 = BufReader::new(s5);
        let (status5, _) = read_http_head(&mut reader5);
        assert!(status5.starts_with("HTTP/1.1 429"), "got {status5}");

        // Drop all 4 clients and wait for server threads to release guards on write/read error or next tick
        drop(active);
        thread::sleep(Duration::from_millis(250));

        // Now a new client should succeed with 200 OK
        let mut s_retry = TcpStream::connect(addr).unwrap();
        s_retry.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s_retry
            .write_all(b"GET /led/stream?fps=10 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reader_retry = BufReader::new(s_retry);
        let (status_retry, _) = read_http_head(&mut reader_retry);
        assert!(status_retry.starts_with("HTTP/1.1 200"), "got {status_retry}");

        let _ = std::fs::remove_file(&fb0);
    }

    #[test]
    fn test_led_stream_releases_slot_immediately_on_static_disconnect() {
        let fb0 = temp_fb0_path("static_disconnect");
        std::fs::write(&fb0, make_raw_fb0(9)).unwrap();
        // 5s heartbeat + static fb0: slot release relies solely on poll() disconnect detection
        let addr = spawn_test_server(fb0.clone(), Duration::from_secs(5));

        let mut active = Vec::new();
        for _ in 0..MAX_LED_STREAM_CLIENTS {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"GET /led/stream?fps=10 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut reader = BufReader::new(s);
            let (status, _) = read_http_head(&mut reader);
            assert!(status.starts_with("HTTP/1.1 200"), "got {status}");
            let first = read_chunk(&mut reader);
            assert_eq!(first.len(), LED_PACKED_BYTES);
            active.push(reader);
        }

        // 5th client must get 429
        let mut s5 = TcpStream::connect(addr).unwrap();
        s5.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s5.write_all(b"GET /led/stream?fps=10 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reader5 = BufReader::new(s5);
        let (status5, _) = read_http_head(&mut reader5);
        assert!(status5.starts_with("HTTP/1.1 429"), "got {status5}");

        // Close 1 client socket and measure how fast a replacement client gets its first frame
        let closed = active.pop().unwrap();
        let start = Instant::now();
        drop(closed);

        let mut got_frame = false;
        while start.elapsed() < Duration::from_millis(300) {
            let mut s_new = TcpStream::connect(addr).unwrap();
            s_new.set_read_timeout(Some(Duration::from_millis(250))).unwrap();
            s_new
                .write_all(b"GET /led/stream?fps=10 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut reader_new = BufReader::new(s_new);
            let (status_new, _) = read_http_head(&mut reader_new);
            if status_new.starts_with("HTTP/1.1 200") {
                let first = read_chunk(&mut reader_new);
                assert_eq!(first.len(), LED_PACKED_BYTES);
                got_frame = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            got_frame,
            "replacement /led/stream client did not receive first frame within 300ms"
        );

        drop(active);
        let _ = std::fs::remove_file(&fb0);
    }

    fn http_json_req(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        content_type: &str,
        body: &str,
    ) -> (u16, serde_json::Value) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut reader = BufReader::new(s);
        let (status, _) = read_http_head(&mut reader);
        let code: u16 = status.split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut resp_body = String::new();
        reader.read_to_string(&mut resp_body).unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&resp_body).unwrap_or_else(|_| serde_json::json!({ "raw": resp_body }));
        (code, json)
    }

    #[test]
    fn test_led_http_api_lifecycle_and_guards() {
        let fb0 = temp_fb0_path("led_api");
        let led_dir = temp_fb0_path("led_api_dir");
        let (addr, eng) =
            spawn_test_server_with_led_dir(fb0, led_dir.clone(), Duration::from_secs(5));

        // 1. GET /led/catalog returns all 11 built-in effects with source and schema
        let (code, cat) = http_json_req(addr, "GET", "/led/catalog", "application/json", "");
        assert_eq!(code, 200);
        let effects = cat["effects"].as_array().unwrap();
        assert_eq!(effects.len(), 11);
        assert_eq!(effects[0]["id"], "None");
        assert!(effects.iter().any(|e| e["id"] == "Candle" && e["builtin"] == true));
        assert!(effects.iter().any(|e| e["id"] == "Fire" && e["source"].as_str().unwrap().contains("Float32Array")));

        // 2. Built-in protection: PUT and DELETE built-in -> 409 Conflict
        let (code, _) = http_json_req(addr, "PUT", "/led/effects/Matrix", "text/javascript", "({ render(){} })");
        assert_eq!(code, 409);
        let (code, _) = http_json_req(addr, "DELETE", "/led/effects/Matrix", "application/json", "");
        assert_eq!(code, 409);

        // 3. Path traversal -> 400 Bad Request
        let (code, _) = http_json_req(addr, "PUT", "/led/effects/../evil", "text/javascript", "({ render(){} })");
        assert_eq!(code, 400);

        // 4. Dry-run failure (infinite loop) -> 400 Bad Request
        let (code, err_body) = http_json_req(
            addr,
            "PUT",
            "/led/effects/bad_loop",
            "application/json",
            r#"{"source":"({ meta:{name:'Bad'}, schema:{}, render(){ while(true){} } })"}"#,
        );
        assert_eq!(code, 400, "got {err_body}");

        // 5. Valid custom effect via JSON body -> 200 OK
        let custom = r#"{"source":"({ meta:{name:'TestFx',description:'ok'}, schema:{ gain:{type:'number',min:0,max:1,step:0.1,default:0.5} }, render(ctx,vars,state,LEDS,out){ ctx.set(out,0,vars.gain,0,0); } })"}"#;
        let (code, created) = http_json_req(addr, "PUT", "/led/effects/test_fx", "application/json", custom);
        assert_eq!(code, 200, "got {created}");
        assert_eq!(created["id"], "test_fx");
        assert_eq!(created["builtin"], false);

        // 6. PUT /led/effects/Matrix/vars valid & invalid
        let (code, _) = http_json_req(
            addr,
            "PUT",
            "/led/effects/Matrix/vars",
            "application/json",
            r#"{"unknown_key":1}"#,
        );
        assert_eq!(code, 400);

        let (code, vresp) = http_json_req(
            addr,
            "PUT",
            "/led/effects/Matrix/vars",
            "application/json",
            r##"{"head_color":"#ff00aa"}"##,
        );
        assert_eq!(code, 200, "got {vresp}");
        assert_eq!(vresp["has_override"], true);
        assert_eq!(vresp["vars"]["head_color"], "#ff00aa");

        let (code, vreset) = http_json_req(addr, "DELETE", "/led/effects/Matrix/vars", "application/json", "");
        assert_eq!(code, 200);
        assert_eq!(vreset["has_override"], false);
        assert_eq!(vreset["vars"]["head_color"], "#d8ffe0");

        // 7. POST /led/runtime selects custom effect, then DELETE switches back to "None"
        let (code, rt) = http_json_req(
            addr,
            "POST",
            "/led/runtime",
            "application/json",
            r#"{"on":false,"effect":"test_fx","rgb":[0.5,0.5,1.0],"led_speed":1.5}"#,
        );
        assert_eq!(code, 200, "got {rt}");
        assert_eq!(rt["effect"], "test_fx");

        let (code, del) = http_json_req(addr, "DELETE", "/led/effects/test_fx", "application/json", "");
        assert_eq!(code, 200, "got {del}");
        assert_eq!(del["runtime"]["effect"], "None");

        let (code, rt2) = http_json_req(addr, "GET", "/led/runtime", "application/json", "");
        assert_eq!(code, 200);
        assert_eq!(rt2["effect"], "None");

        eng.shutdown();
        let _ = std::fs::remove_dir_all(&led_dir);
    }
}
