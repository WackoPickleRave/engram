use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::Value;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_WS_URL: &str = "ws://127.0.0.1:1234";

fn parse_ws_host_port(ws_url: &str) -> Result<(String, u16, String)> {
    let stripped = ws_url
        .strip_prefix("ws://")
        .ok_or_else(|| anyhow!("unsupported WebSocket URL (expected ws://): {ws_url}"))?;
    let (host_port, path) = match stripped.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (stripped, "/".to_string()),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().context("invalid WS port")?),
        None => (host_port.to_string(), 80),
    };
    Ok((host, port, path))
}

struct WsClient {
    stream: TcpStream,
}

impl WsClient {
    fn connect(ws_url: &str) -> Result<Self> {
        let (host, port, path) = parse_ws_host_port(ws_url)?;
        let addr = format!("{host}:{port}");
        let mut stream = TcpStream::connect(&addr)
            .with_context(|| format!("failed to connect to CamillaDSP WS at {addr}"))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut raw_key = [0u8; 16];
        raw_key[..16].copy_from_slice(&nanos.to_le_bytes());
        let key = BASE64.encode(raw_key);

        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes())?;

        let mut hdr = Vec::with_capacity(512);
        let mut byte = [0u8; 1];
        while !hdr.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte)?;
            hdr.push(byte[0]);
            if hdr.len() > 8192 {
                bail!("WebSocket handshake response too large");
            }
        }
        let hdr_str = String::from_utf8_lossy(&hdr);
        if !hdr_str.lines().next().unwrap_or("").contains("101") {
            bail!("WebSocket handshake failed: {}", hdr_str.lines().next().unwrap_or(""));
        }
        Ok(Self { stream })
    }

    fn send_text(&mut self, text: &str) -> Result<()> {
        let data = text.as_bytes();
        let mut frame = Vec::with_capacity(data.len() + 14);
        frame.push(0x81); // FIN + text
        let len = data.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        frame.extend_from_slice(&mask);
        for (i, &b) in data.iter().enumerate() {
            frame.push(b ^ mask[i % 4]);
        }
        self.stream.write_all(&frame)?;
        Ok(())
    }

    fn recv_text(&mut self) -> Result<String> {
        loop {
            let mut b = [0u8; 2];
            self.stream.read_exact(&mut b)?;
            let opcode = b[0] & 0x0f;
            let masked = (b[1] & 0x80) != 0;
            let mut len = (b[1] & 0x7f) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                self.stream.read_exact(&mut ext)?;
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                self.stream.read_exact(&mut ext)?;
                len = u64::from_be_bytes(ext) as usize;
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.stream.read_exact(&mut m)?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; len];
            self.stream.read_exact(&mut payload)?;
            if let Some(m) = mask {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= m[i % 4];
                }
            }
            match opcode {
                0x8 => bail!("WebSocket closed by peer"),
                0x9 => {
                    // Pong
                    let mut pong = Vec::with_capacity(payload.len() + 6);
                    pong.push(0x8a);
                    pong.push(0x80 | (payload.len().min(125) as u8));
                    pong.extend_from_slice(&[0u8; 4]);
                    pong.extend_from_slice(&payload[..payload.len().min(125)]);
                    let _ = self.stream.write_all(&pong);
                    continue;
                }
                0x1 | 0x0 => return Ok(String::from_utf8(payload)?),
                _ => continue,
            }
        }
    }

    fn call(&mut self, payload: &Value) -> Result<Value> {
        self.send_text(&payload.to_string())?;
        let resp = self.recv_text()?;
        Ok(serde_json::from_str(&resp)?)
    }
}

pub fn get_state(ws_url: &str) -> Result<String> {
    let mut client = WsClient::connect(ws_url)?;
    let resp = client.call(&Value::String("GetState".to_string()))?;
    let obj = resp
        .get("GetState")
        .ok_or_else(|| anyhow!("unexpected GetState response: {resp}"))?;
    if obj.get("result").and_then(|v| v.as_str()) != Some("Ok") {
        bail!("GetState error: {resp}");
    }
    Ok(obj
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown")
        .to_string())
}

pub fn get_config(ws_url: &str) -> Result<String> {
    let mut client = WsClient::connect(ws_url)?;
    let resp = client.call(&Value::String("GetConfig".to_string()))?;
    let obj = resp
        .get("GetConfig")
        .ok_or_else(|| anyhow!("unexpected GetConfig response: {resp}"))?;
    if obj.get("result").and_then(|v| v.as_str()) != Some("Ok") {
        bail!("GetConfig error: {resp}");
    }
    Ok(obj
        .get("value")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing GetConfig value"))?
        .to_string())
}

pub fn set_config(ws_url: &str, yaml: &str) -> Result<()> {
    let mut client = WsClient::connect(ws_url)?;
    let req = serde_json::json!({ "SetConfig": yaml });
    let resp = client.call(&req)?;
    let obj = resp
        .get("SetConfig")
        .ok_or_else(|| anyhow!("unexpected SetConfig response: {resp}"))?;
    if obj.get("result").and_then(|v| v.as_str()) != Some("Ok") {
        bail!("SetConfig rejected by CamillaDSP: {resp}");
    }
    Ok(())
}
