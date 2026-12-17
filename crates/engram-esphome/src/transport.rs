use std::sync::Arc;

use base64::Engine;
use prost::Message;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpStream;

use crate::error::EspHomeError;
use crate::EspHomeMessage;

pub const PREAMBLE_PLAINTEXT: u8 = 0x00;
pub const PREAMBLE_NOISE: u8 = 0x01;
pub const NOISE_HELLO: [u8; 3] = [0x01, 0x00, 0x00];
pub const NOISE_PROTOCOL_NAME: &str = "Noise_NNpsk0_25519_ChaChaPoly_SHA256";
pub const NOISE_PROLOGUE: &[u8] = b"NoiseAPIInit\x00\x00";
const MAX_PLAINTEXT_FRAME: usize = 4 * 1024 * 1024;
const MAX_NOISE_MESSAGE: usize = 65535;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawPacket {
    pub msg_type: u32,
    pub payload: Vec<u8>,
}

impl RawPacket {
    pub fn encode_message<M: EspHomeMessage>(msg: &M) -> Self {
        Self {
            msg_type: M::MSG_ID,
            payload: msg.encode_to_vec(),
        }
    }

    pub fn decode_message<M: Message + Default>(&self) -> Result<M, EspHomeError> {
        Ok(M::decode(self.payload.as_slice())?)
    }
}

pub fn decode_noise_psk(psk_b64: &str) -> Result<[u8; 32], EspHomeError> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(psk_b64.trim())
        .map_err(|e| EspHomeError::InvalidPsk(e.to_string()))?;
    if raw.len() != 32 {
        return Err(EspHomeError::InvalidPsk(format!(
            "expected 32 bytes, got {}",
            raw.len()
        )));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&raw);
    Ok(out)
}

pub fn encode_varint(mut value: u32, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

pub async fn read_varint<R: AsyncRead + Unpin>(reader: &mut R) -> Result<u32, EspHomeError> {
    let mut result: u32 = 0;
    let mut shift: u32 = 0;
    loop {
        let mut buf = [0u8; 1];
        match reader.read_exact(&mut buf).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(EspHomeError::Closed);
            }
            Err(e) => return Err(EspHomeError::Io(e)),
        }
        let byte = buf[0];
        result |= u32::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 35 {
            return Err(EspHomeError::Protocol("varint overflow".into()));
        }
    }
}

pub fn encode_plaintext_frame(msg_type: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 10 + payload.len());
    out.push(PREAMBLE_PLAINTEXT);
    encode_varint(payload.len() as u32, &mut out);
    encode_varint(msg_type, &mut out);
    out.extend_from_slice(payload);
    out
}

pub async fn read_plaintext_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<RawPacket, EspHomeError> {
    let mut preamble = [0u8; 1];
    match reader.read_exact(&mut preamble).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(EspHomeError::Closed);
        }
        Err(e) => return Err(EspHomeError::Io(e)),
    }
    if preamble[0] != PREAMBLE_PLAINTEXT {
        return Err(EspHomeError::Protocol(format!(
            "expected plaintext preamble 0x00, got 0x{:02x}",
            preamble[0]
        )));
    }
    let length = read_varint(reader).await? as usize;
    if length > MAX_PLAINTEXT_FRAME {
        return Err(EspHomeError::Protocol(format!(
            "plaintext frame too large: {length}"
        )));
    }
    let msg_type = read_varint(reader).await?;
    let mut payload = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut payload).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                EspHomeError::Closed
            } else {
                EspHomeError::Io(e)
            }
        })?;
    }
    Ok(RawPacket { msg_type, payload })
}

async fn write_noise_raw_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    data: &[u8],
) -> Result<(), EspHomeError> {
    if data.len() > u16::MAX as usize {
        return Err(EspHomeError::Protocol(format!(
            "noise frame exceeds u16::MAX: {}",
            data.len()
        )));
    }
    let len = data.len() as u16;
    let header = [PREAMBLE_NOISE, (len >> 8) as u8, (len & 0xFF) as u8];
    writer.write_all(&header).await?;
    writer.write_all(data).await?;
    Ok(())
}

async fn read_noise_raw_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Vec<u8>, EspHomeError> {
    let mut header = [0u8; 3];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(EspHomeError::Closed);
        }
        Err(e) => return Err(EspHomeError::Io(e)),
    }
    if header[0] != PREAMBLE_NOISE {
        return Err(EspHomeError::Protocol(format!(
            "expected noise preamble 0x01, got 0x{:02x}",
            header[0]
        )));
    }
    let len = u16::from_be_bytes([header[1], header[2]]) as usize;
    let mut frame = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut frame).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                EspHomeError::Closed
            } else {
                EspHomeError::Io(e)
            }
        })?;
    }
    Ok(frame)
}

#[derive(Debug, Clone, Default)]
pub struct NoisePeerInfo {
    pub server_name: Option<String>,
    pub server_mac: Option<String>,
}

pub enum FrameReader {
    Plaintext(OwnedReadHalf),
    Noise {
        reader: OwnedReadHalf,
        cipher: Arc<snow::StatelessTransportState>,
        nonce: u64,
    },
}

pub enum FrameWriter {
    Plaintext(OwnedWriteHalf),
    Noise {
        writer: OwnedWriteHalf,
        cipher: Arc<snow::StatelessTransportState>,
        nonce: u64,
    },
}

impl FrameReader {
    pub async fn read_packet(&mut self) -> Result<RawPacket, EspHomeError> {
        match self {
            FrameReader::Plaintext(r) => read_plaintext_frame(r).await,
            FrameReader::Noise {
                reader,
                cipher,
                nonce,
            } => {
                let encrypted = read_noise_raw_frame(reader).await?;
                let mut decrypted = vec![0u8; encrypted.len().max(64)];
                let len = cipher
                    .read_message(*nonce, &encrypted, &mut decrypted)
                    .map_err(|e| EspHomeError::Protocol(format!("noise decrypt failed: {e}")))?;
                *nonce = nonce
                    .checked_add(1)
                    .ok_or_else(|| EspHomeError::Protocol("noise recv nonce overflow".into()))?;
                if len < 4 {
                    return Err(EspHomeError::Protocol(format!(
                        "noise inner frame too short: {len} bytes"
                    )));
                }
                let msg_type = u16::from_be_bytes([decrypted[0], decrypted[1]]) as u32;
                let payload_len = u16::from_be_bytes([decrypted[2], decrypted[3]]) as usize;
                let end = 4usize.checked_add(payload_len).ok_or_else(|| {
                    EspHomeError::Protocol("noise inner payload_len overflow".into())
                })?;
                if end > len {
                    return Err(EspHomeError::Protocol(format!(
                        "noise inner payload_len {payload_len} exceeds decrypted frame length {}",
                        len - 4
                    )));
                }
                let payload = decrypted[4..end].to_vec();
                Ok(RawPacket { msg_type, payload })
            }
        }
    }
}

impl FrameWriter {
    pub async fn write_packet(&mut self, packet: &RawPacket) -> Result<(), EspHomeError> {
        match self {
            FrameWriter::Plaintext(w) => {
                let encoded = encode_plaintext_frame(packet.msg_type, &packet.payload);
                w.write_all(&encoded).await?;
                w.flush().await?;
                Ok(())
            }
            FrameWriter::Noise {
                writer,
                cipher,
                nonce,
            } => {
                let msg_type = u16::try_from(packet.msg_type).map_err(|_| {
                    EspHomeError::Protocol(format!("msg_type {} exceeds u16", packet.msg_type))
                })?;
                let payload_len = u16::try_from(packet.payload.len()).map_err(|_| {
                    EspHomeError::Protocol(format!(
                        "noise payload {} exceeds u16",
                        packet.payload.len()
                    ))
                })?;
                let mut inner = Vec::with_capacity(4 + packet.payload.len());
                inner.extend_from_slice(&msg_type.to_be_bytes());
                inner.extend_from_slice(&payload_len.to_be_bytes());
                inner.extend_from_slice(&packet.payload);

                let mut encrypted = vec![0u8; (inner.len() + 64).min(MAX_NOISE_MESSAGE)];
                let enc_len = cipher
                    .write_message(*nonce, &inner, &mut encrypted)
                    .map_err(|e| EspHomeError::Protocol(format!("noise encrypt failed: {e}")))?;
                *nonce = nonce
                    .checked_add(1)
                    .ok_or_else(|| EspHomeError::Protocol("noise send nonce overflow".into()))?;
                write_noise_raw_frame(writer, &encrypted[..enc_len]).await?;
                writer.flush().await?;
                Ok(())
            }
        }
    }

    pub async fn write_message<M: EspHomeMessage>(&mut self, msg: &M) -> Result<(), EspHomeError> {
        let packet = RawPacket::encode_message(msg);
        self.write_packet(&packet).await
    }
}

pub async fn connect_transport(
    stream: TcpStream,
    noise_psk: Option<&str>,
) -> Result<(FrameReader, FrameWriter, Option<NoisePeerInfo>), EspHomeError> {
    let _ = stream.set_nodelay(true);
    let trimmed_psk = noise_psk.map(str::trim).filter(|s| !s.is_empty());
    let Some(psk_b64) = trimmed_psk else {
        let (r, w) = stream.into_split();
        return Ok((FrameReader::Plaintext(r), FrameWriter::Plaintext(w), None));
    };

    let psk = decode_noise_psk(psk_b64)?;
    let params: snow::params::NoiseParams = NOISE_PROTOCOL_NAME
        .parse()
        .map_err(|e| EspHomeError::Handshake(format!("invalid noise params: {e}")))?;
    let mut handshake = snow::Builder::new(params)
        .prologue(NOISE_PROLOGUE)
        .psk(0, &psk)
        .build_initiator()
        .map_err(|e| EspHomeError::Handshake(format!("build initiator failed: {e}")))?;

    let (mut reader, mut writer) = stream.into_split();

    // Send NOISE_HELLO + handshake message 1 prefixed with 0x00
    let mut hs_out = vec![0u8; 1024];
    let hs_len = handshake
        .write_message(&[], &mut hs_out)
        .map_err(|e| EspHomeError::Handshake(format!("write handshake msg1 failed: {e}")))?;
    let mut hs_frame = Vec::with_capacity(1 + hs_len);
    hs_frame.push(0x00);
    hs_frame.extend_from_slice(&hs_out[..hs_len]);

    writer.write_all(&NOISE_HELLO).await?;
    write_noise_raw_frame(&mut writer, &hs_frame).await?;
    writer.flush().await?;

    // Read ServerHello frame
    let server_hello = read_noise_raw_frame(&mut reader).await?;
    if server_hello.is_empty() {
        return Err(EspHomeError::Handshake("empty ServerHello".into()));
    }
    if server_hello[0] != 0x01 {
        return Err(EspHomeError::Handshake(format!(
            "unsupported Noise protocol byte 0x{:02x}",
            server_hello[0]
        )));
    }
    let peer_info = parse_server_hello(&server_hello[1..]);

    // Read ServerHandshake frame
    let server_hs = read_noise_raw_frame(&mut reader).await?;
    if server_hs.is_empty() {
        return Err(EspHomeError::Handshake("empty server handshake".into()));
    }
    if server_hs[0] != 0x00 {
        let err_text = String::from_utf8_lossy(&server_hs[1..]).to_string();
        return Err(EspHomeError::Handshake(format!(
            "server rejected handshake (code 0x{:02x}): {err_text}",
            server_hs[0]
        )));
    }

    let mut scratch = vec![0u8; 1024];
    handshake
        .read_message(&server_hs[1..], &mut scratch)
        .map_err(|e| EspHomeError::Handshake(format!("invalid PSK or handshake: {e}")))?;

    let transport = Arc::new(
        handshake
            .into_stateless_transport_mode()
            .map_err(|e| EspHomeError::Handshake(format!("transport transition failed: {e}")))?,
    );

    Ok((
        FrameReader::Noise {
            reader,
            cipher: Arc::clone(&transport),
            nonce: 0,
        },
        FrameWriter::Noise {
            writer,
            cipher: transport,
            nonce: 0,
        },
        Some(peer_info),
    ))
}

/// Server-side Noise acceptor used for local integration tests.
pub async fn accept_noise_transport(
    stream: TcpStream,
    psk_b64: &str,
    server_name: &str,
) -> Result<(FrameReader, FrameWriter), EspHomeError> {
    let psk = decode_noise_psk(psk_b64)?;
    let params: snow::params::NoiseParams = NOISE_PROTOCOL_NAME
        .parse()
        .map_err(|e| EspHomeError::Handshake(format!("invalid noise params: {e}")))?;
    let mut handshake = snow::Builder::new(params)
        .prologue(NOISE_PROLOGUE)
        .psk(0, &psk)
        .build_responder()
        .map_err(|e| EspHomeError::Handshake(format!("build responder failed: {e}")))?;

    let (mut reader, mut writer) = stream.into_split();

    let client_hello = read_noise_raw_frame(&mut reader).await?;
    if !client_hello.is_empty() {
        return Err(EspHomeError::Handshake("expected empty Noise hello".into()));
    }

    let client_hs = read_noise_raw_frame(&mut reader).await?;
    if client_hs.is_empty() || client_hs[0] != 0x00 {
        return Err(EspHomeError::Handshake("invalid client handshake frame".into()));
    }

    let mut hello_payload = Vec::with_capacity(2 + server_name.len());
    hello_payload.push(0x01);
    hello_payload.extend_from_slice(server_name.as_bytes());
    hello_payload.push(0x00);
    write_noise_raw_frame(&mut writer, &hello_payload).await?;

    let mut scratch = vec![0u8; 1024];
    handshake
        .read_message(&client_hs[1..], &mut scratch)
        .map_err(|e| EspHomeError::Handshake(format!("responder read failed: {e}")))?;

    let mut resp_buf = vec![0u8; 1024];
    let resp_len = handshake
        .write_message(&[], &mut resp_buf)
        .map_err(|e| EspHomeError::Handshake(format!("responder write failed: {e}")))?;
    let mut resp_frame = Vec::with_capacity(1 + resp_len);
    resp_frame.push(0x00);
    resp_frame.extend_from_slice(&resp_buf[..resp_len]);
    write_noise_raw_frame(&mut writer, &resp_frame).await?;
    writer.flush().await?;

    let transport = Arc::new(
        handshake
            .into_stateless_transport_mode()
            .map_err(|e| EspHomeError::Handshake(format!("transport transition failed: {e}")))?,
    );

    Ok((
        FrameReader::Noise {
            reader,
            cipher: Arc::clone(&transport),
            nonce: 0,
        },
        FrameWriter::Noise {
            writer,
            cipher: transport,
            nonce: 0,
        },
    ))
}

fn parse_server_hello(rest: &[u8]) -> NoisePeerInfo {
    let mut info = NoisePeerInfo::default();
    if let Some(first_nul) = rest.iter().position(|&b| b == 0) {
        info.server_name = Some(String::from_utf8_lossy(&rest[..first_nul]).to_string());
        let after = &rest[first_nul + 1..];
        if let Some(second_nul) = after.iter().position(|&b| b == 0) {
            info.server_mac = Some(String::from_utf8_lossy(&after[..second_nul]).to_string());
        }
    }
    info
}
