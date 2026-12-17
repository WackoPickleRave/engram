use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tracing::{debug, warn};
use url::Url;

pub const LED_FRAME_BYTES: usize = 264;
const HEARTBEAT_CHUNK_BYTES: usize = 1;
const DEFAULT_GRACE_PERIOD: Duration = Duration::from_secs(2);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LedLiveSnapshot {
    pub active: bool,
    pub frame: Option<[u8; LED_FRAME_BYTES]>,
    pub seq: u64,
}

#[derive(Clone, Debug)]
pub struct LedFrameHubConfig {
    pub grace_period: Duration,
    pub read_timeout: Duration,
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for LedFrameHubConfig {
    fn default() -> Self {
        Self {
            grace_period: DEFAULT_GRACE_PERIOD,
            read_timeout: DEFAULT_READ_TIMEOUT,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
        }
    }
}

#[derive(Clone, Debug)]
struct UpstreamTarget {
    connect_addr: String,
    host_header: String,
    request_path: String,
}

fn parse_upstream_target(room_correction_url: &str, mock_mode: bool) -> Option<UpstreamTarget> {
    if mock_mode {
        return None;
    }
    let trimmed = room_correction_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = Url::parse(trimmed).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    let connect_addr = format!("{host}:{port}");
    let host_header = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    let base_path = url.path().trim_end_matches('/');
    let request_path = format!("{base_path}/led/stream?fps=20");
    Some(UpstreamTarget {
        connect_addr,
        host_header,
        request_path,
    })
}

struct LifecycleState {
    subscribers: usize,
    worker_running: bool,
}

struct HubInner {
    target: Option<UpstreamTarget>,
    cfg: LedFrameHubConfig,
    lifecycle: Mutex<LifecycleState>,
    sub_tx: watch::Sender<usize>,
    tx: watch::Sender<LedLiveSnapshot>,
}

/// On-demand hub that maintains at most one chunked HTTP connection to Station 2's
/// `/led/stream` endpoint while at least one SSE subscriber is connected.
pub struct LedFrameHub {
    inner: Arc<HubInner>,
}

pub struct LedFrameSubscription {
    inner: Arc<HubInner>,
    rx: watch::Receiver<LedLiveSnapshot>,
}

impl LedFrameSubscription {
    pub fn snapshot(&mut self) -> LedLiveSnapshot {
        self.rx.borrow_and_update().clone()
    }

    pub async fn changed(&mut self) -> Option<LedLiveSnapshot> {
        if self.rx.changed().await.is_err() {
            return None;
        }
        Some(self.rx.borrow_and_update().clone())
    }
}

impl Drop for LedFrameSubscription {
    fn drop(&mut self) {
        let mut st = self.inner.lifecycle.lock().unwrap();
        st.subscribers = st.subscribers.saturating_sub(1);
        self.inner.sub_tx.send_replace(st.subscribers);
    }
}

impl LedFrameHub {
    pub fn new(room_correction_url: &str, mock_mode: bool) -> Self {
        Self::with_config(room_correction_url, mock_mode, LedFrameHubConfig::default())
    }

    pub fn with_config(
        room_correction_url: &str,
        mock_mode: bool,
        cfg: LedFrameHubConfig,
    ) -> Self {
        let target = parse_upstream_target(room_correction_url, mock_mode);
        let (tx, _rx) = watch::channel(LedLiveSnapshot::default());
        let (sub_tx, _sub_rx) = watch::channel(0usize);
        Self {
            inner: Arc::new(HubInner {
                target,
                cfg,
                lifecycle: Mutex::new(LifecycleState {
                    subscribers: 0,
                    worker_running: false,
                }),
                sub_tx,
                tx,
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.target.is_some()
    }

    pub fn subscriber_count(&self) -> usize {
        self.inner.lifecycle.lock().unwrap().subscribers
    }

    pub fn subscribe(&self) -> LedFrameSubscription {
        let rx = self.inner.tx.subscribe();
        let spawn_sub_rx = {
            let mut st = self.inner.lifecycle.lock().unwrap();
            st.subscribers += 1;
            self.inner.sub_tx.send_replace(st.subscribers);
            if self.inner.target.is_some() && !st.worker_running {
                st.worker_running = true;
                Some(self.inner.sub_tx.subscribe())
            } else {
                None
            }
        };
        if let Some(sub_rx) = spawn_sub_rx {
            let inner = Arc::clone(&self.inner);
            tokio::spawn(run_worker(inner, sub_rx));
        }
        LedFrameSubscription {
            inner: Arc::clone(&self.inner),
            rx,
        }
    }
}

fn publish_inactive(tx: &watch::Sender<LedLiveSnapshot>) {
    tx.send_modify(|snap| {
        if snap.active || snap.frame.is_some() {
            snap.active = false;
            snap.frame = None;
            snap.seq = snap.seq.wrapping_add(1);
        }
    });
}

fn publish_frame(tx: &watch::Sender<LedLiveSnapshot>, frame: [u8; LED_FRAME_BYTES]) {
    tx.send_modify(|snap| {
        snap.active = true;
        snap.frame = Some(frame);
        snap.seq = snap.seq.wrapping_add(1);
    });
}

/// Waits until subscriber count becomes `> 0` (returns `true`),
/// or `grace_period` elapses while count stays `0` (returns `false`).
async fn wait_grace_or_resubscribe(
    sub_rx: &mut watch::Receiver<usize>,
    grace_period: Duration,
) -> bool {
    if *sub_rx.borrow_and_update() > 0 {
        return true;
    }
    let deadline = tokio::time::sleep(grace_period);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => {
                return *sub_rx.borrow() > 0;
            }
            res = sub_rx.changed() => {
                match res {
                    Ok(()) => {
                        if *sub_rx.borrow_and_update() > 0 {
                            return true;
                        }
                    }
                    Err(_) => return false,
                }
            }
        }
    }
}

/// Resolves only when subscriber count drops to `0` and stays `0` for `grace_period`.
async fn wait_until_grace_expired(
    sub_rx: &mut watch::Receiver<usize>,
    grace_period: Duration,
) {
    loop {
        if *sub_rx.borrow_and_update() > 0 {
            if sub_rx.changed().await.is_err() {
                return;
            }
            continue;
        }
        if !wait_grace_or_resubscribe(sub_rx, grace_period).await {
            return;
        }
    }
}

fn try_stop_worker(inner: &HubInner) -> bool {
    let mut st = inner.lifecycle.lock().unwrap();
    if st.subscribers == 0 {
        st.worker_running = false;
        publish_inactive(&inner.tx);
        true
    } else {
        false
    }
}

async fn run_worker(inner: Arc<HubInner>, mut sub_rx: watch::Receiver<usize>) {
    let Some(target) = inner.target.clone() else {
        inner.lifecycle.lock().unwrap().worker_running = false;
        return;
    };

    let mut backoff = inner.cfg.initial_backoff;

    loop {
        if *sub_rx.borrow_and_update() == 0
            && !wait_grace_or_resubscribe(&mut sub_rx, inner.cfg.grace_period).await
            && try_stop_worker(&inner)
        {
            return;
        }

        let stream_res = tokio::select! {
            res = stream_upstream(&target, inner.cfg.read_timeout, &inner.tx, &mut backoff, inner.cfg.initial_backoff) => Some(res),
            _ = wait_until_grace_expired(&mut sub_rx, inner.cfg.grace_period) => None,
        };

        match stream_res {
            None => {
                if try_stop_worker(&inner) {
                    return;
                }
                continue;
            }
            Some(Ok(())) => {
                debug!("LED upstream stream ended; reconnecting");
                publish_inactive(&inner.tx);
            }
            Some(Err(e)) => {
                warn!("LED upstream stream error: {e}");
                publish_inactive(&inner.tx);
            }
        }

        let delay = backoff;
        backoff = (backoff * 2).min(inner.cfg.max_backoff);

        let grace_expired = tokio::select! {
            _ = tokio::time::sleep(delay) => false,
            _ = wait_until_grace_expired(&mut sub_rx, inner.cfg.grace_period) => true,
        };
        if grace_expired && try_stop_worker(&inner) {
            return;
        }
    }
}

async fn stream_upstream(
    target: &UpstreamTarget,
    read_timeout: Duration,
    tx: &watch::Sender<LedLiveSnapshot>,
    backoff: &mut Duration,
    initial_backoff: Duration,
) -> Result<(), String> {
    let mut stream = tokio::time::timeout(read_timeout, TcpStream::connect(&target.connect_addr))
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|e| format!("connect failed: {e}"))?;

    let _ = stream.set_nodelay(true);
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        target.request_path, target.host_header
    );
    tokio::time::timeout(read_timeout, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| "write request timeout".to_string())?
        .map_err(|e| format!("write request failed: {e}"))?;

    let mut reader = BufReader::new(stream);

    // Status line
    let mut status_line = String::new();
    let n = tokio::time::timeout(read_timeout, reader.read_line(&mut status_line))
        .await
        .map_err(|_| "status read timeout".to_string())?
        .map_err(|e| format!("status read failed: {e}"))?;
    if n == 0 {
        return Err("empty HTTP status line".to_string());
    }
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| format!("invalid status line: {}", status_line.trim()))?;
    if status_code != 200 {
        return Err(format!("unexpected HTTP status {status_code}"));
    }

    // Headers
    let mut is_chunked = false;
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(read_timeout, reader.read_line(&mut line))
            .await
            .map_err(|_| "header read timeout".to_string())?
            .map_err(|e| format!("header read failed: {e}"))?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }
    if !is_chunked {
        return Err("missing Transfer-Encoding: chunked".to_string());
    }

    let mut got_frame = false;

    // Chunked body loop
    loop {
        let mut size_line = String::new();
        let n = tokio::time::timeout(read_timeout, reader.read_line(&mut size_line))
            .await
            .map_err(|_| "chunk size read timeout".to_string())?
            .map_err(|e| format!("chunk size read failed: {e}"))?;
        if n == 0 {
            return Ok(());
        }
        let hex_part = size_line.trim().split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex_part, 16)
            .map_err(|_| format!("invalid chunk size: {}", size_line.trim()))?;

        match size {
            0 => return Ok(()),
            LED_FRAME_BYTES => {
                let mut frame = [0u8; LED_FRAME_BYTES];
                tokio::time::timeout(read_timeout, reader.read_exact(&mut frame))
                    .await
                    .map_err(|_| "frame payload read timeout".to_string())?
                    .map_err(|e| format!("frame payload read failed: {e}"))?;
                read_crlf(&mut reader, read_timeout).await?;
                if !got_frame {
                    got_frame = true;
                    *backoff = initial_backoff;
                }
                publish_frame(tx, frame);
            }
            HEARTBEAT_CHUNK_BYTES => {
                let mut hb = [0u8; 1];
                tokio::time::timeout(read_timeout, reader.read_exact(&mut hb))
                    .await
                    .map_err(|_| "heartbeat payload read timeout".to_string())?
                    .map_err(|e| format!("heartbeat payload read failed: {e}"))?;
                read_crlf(&mut reader, read_timeout).await?;
            }
            other => {
                return Err(format!("unexpected chunk size {other}"));
            }
        }
    }
}

async fn read_crlf<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    read_timeout: Duration,
) -> Result<(), String> {
    let mut crlf = [0u8; 2];
    tokio::time::timeout(read_timeout, reader.read_exact(&mut crlf))
        .await
        .map_err(|_| "chunk CRLF read timeout".to_string())?
        .map_err(|e| format!("chunk CRLF read failed: {e}"))?;
    if &crlf != b"\r\n" {
        return Err("malformed chunk terminator".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    fn test_hub_config() -> LedFrameHubConfig {
        LedFrameHubConfig {
            grace_period: Duration::from_millis(120),
            read_timeout: Duration::from_millis(600),
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(150),
        }
    }

    async fn write_chunked_headers(stream: &mut TcpStream) {
        let hdr = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\n\r\n";
        stream.write_all(hdr.as_bytes()).await.unwrap();
    }

    async fn write_chunk(stream: &mut TcpStream, data: &[u8]) {
        let head = format!("{:x}\r\n", data.len());
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(data).await.unwrap();
        stream.write_all(b"\r\n").await.unwrap();
    }

    #[tokio::test]
    async fn test_disabled_when_empty_or_mock_mode() {
        let h1 = LedFrameHub::with_config("", false, test_hub_config());
        assert!(!h1.is_enabled());
        let mut s1 = h1.subscribe();
        assert!(!s1.snapshot().active);

        let h2 = LedFrameHub::with_config("http://127.0.0.1:1235", true, test_hub_config());
        assert!(!h2.is_enabled());
        let mut s2 = h2.subscribe();
        assert!(!s2.snapshot().active);
    }

    #[tokio::test]
    async fn test_on_demand_connect_fanout_cached_frame_and_grace_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connect_count = Arc::new(AtomicUsize::new(0));
        let cc = Arc::clone(&connect_count);

        let (drop_tx, mut drop_rx) = tokio::sync::mpsc::channel::<()>(4);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                cc.fetch_add(1, Ordering::SeqCst);
                let drop_tx = drop_tx.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    write_chunked_headers(&mut sock).await;
                    let frame1 = [42u8; LED_FRAME_BYTES];
                    write_chunk(&mut sock, &frame1).await;
                    // Send a heartbeat so connection stays healthy
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    let _ = write_chunk(&mut sock, &[0u8]).await;
                    // Wait until client closes
                    let mut tmp = [0u8; 16];
                    loop {
                        match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                    let _ = drop_tx.send(()).await;
                });
            }
        });

        let hub = LedFrameHub::with_config(
            &format!("http://{addr}"),
            false,
            test_hub_config(),
        );
        // No subscribers -> 0 upstream connections
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(connect_count.load(Ordering::SeqCst), 0);

        // First subscriber (0 -> 1) opens exactly 1 upstream connection
        let mut sub1 = hub.subscribe();
        let snap1 = sub1.changed().await.unwrap();
        assert!(snap1.active);
        assert_eq!(snap1.frame, Some([42u8; LED_FRAME_BYTES]));
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);

        // Second subscriber gets cached frame immediately without opening a 2nd upstream
        let mut sub2 = hub.subscribe();
        let snap2 = sub2.snapshot();
        assert!(snap2.active);
        assert_eq!(snap2.frame, Some([42u8; LED_FRAME_BYTES]));
        assert_eq!(connect_count.load(Ordering::SeqCst), 1);

        // Drop sub1 -> still 1 subscriber, upstream remains open
        drop(sub1);
        tokio::time::sleep(Duration::from_millis(160)).await;
        assert!(drop_rx.try_recv().is_err(), "upstream must stay open while sub2 active");

        // Drop sub2 -> 1 -> 0, grace period expires -> upstream closes cleanly
        drop(sub2);
        tokio::time::timeout(Duration::from_secs(2), drop_rx.recv())
            .await
            .expect("upstream should close after grace period");
    }

    #[tokio::test]
    async fn test_upstream_error_publishes_inactive_and_reconnects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempt = Arc::new(AtomicUsize::new(0));
        let att = Arc::clone(&attempt);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = att.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    write_chunked_headers(&mut sock).await;
                    if n == 0 {
                        let f1 = [11u8; LED_FRAME_BYTES];
                        write_chunk(&mut sock, &f1).await;
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        // Abruptly close socket to simulate Station 2 restart
                    } else {
                        let f2 = [99u8; LED_FRAME_BYTES];
                        write_chunk(&mut sock, &f2).await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                });
            }
        });

        let hub = LedFrameHub::with_config(
            &format!("http://{addr}"),
            false,
            test_hub_config(),
        );
        let mut sub = hub.subscribe();

        let s1 = sub.changed().await.unwrap();
        assert!(s1.active);
        assert_eq!(s1.frame, Some([11u8; LED_FRAME_BYTES]));

        // Upstream dropped -> active becomes false and stale frame cleared
        let s2 = sub.changed().await.unwrap();
        assert!(!s2.active);
        assert_eq!(s2.frame, None);

        // Hub reconnects automatically and resumes with new frame
        let s3 = tokio::time::timeout(Duration::from_secs(2), sub.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(s3.active);
        assert_eq!(s3.frame, Some([99u8; LED_FRAME_BYTES]));
    }

    #[tokio::test]
    async fn test_resubscribe_during_backoff_grace_resumes_without_hanging() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempt = Arc::new(AtomicUsize::new(0));
        let att = Arc::clone(&attempt);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let n = att.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf).await;
                    write_chunked_headers(&mut sock).await;
                    if n == 0 {
                        // Immediate EOF after headers to force reconnect/backoff
                        return;
                    }
                    let frame = [55u8; LED_FRAME_BYTES];
                    write_chunk(&mut sock, &frame).await;
                    tokio::time::sleep(Duration::from_secs(2)).await;
                });
            }
        });

        let cfg = LedFrameHubConfig {
            grace_period: Duration::from_millis(160),
            read_timeout: Duration::from_millis(600),
            initial_backoff: Duration::from_millis(120),
            max_backoff: Duration::from_millis(240),
        };
        let hub = LedFrameHub::with_config(&format!("http://{addr}"), false, cfg);

        // sub1 triggers connection 0 (which immediately EOFs -> enters 120ms backoff)
        let sub1 = hub.subscribe();
        tokio::time::sleep(Duration::from_millis(30)).await;
        // Drop sub1 while in backoff (subscribers == 0)
        drop(sub1);
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Resubscribe before grace_period expires -> worker must wake and deliver frame
        let mut sub2 = hub.subscribe();
        let snap = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(s) = sub2.changed().await {
                    if s.active && s.frame == Some([55u8; LED_FRAME_BYTES]) {
                        return s;
                    }
                }
            }
        })
        .await
        .expect("sub2 must receive frame without hanging");
        assert!(snap.active);
    }
}
