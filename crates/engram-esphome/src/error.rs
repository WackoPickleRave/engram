use thiserror::Error;

#[derive(Debug, Error)]
pub enum EspHomeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("noise handshake error: {0}")]
    Handshake(String),

    #[error("invalid Noise PSK: {0}")]
    InvalidPsk(String),

    #[error("authentication failed (invalid password)")]
    AuthFailed,

    #[error("protobuf decode error: {0}")]
    Decode(#[from] prost::DecodeError),

    #[error("operation timed out: {0}")]
    Timeout(String),

    #[error("client not connected")]
    NotConnected,

    #[error("connection closed by peer")]
    Closed,
}
