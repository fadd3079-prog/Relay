use thiserror::Error;

use crate::MAX_PAYLOAD_LEN;

/// Errors produced while encoding or decoding PocketCam packets.
///
/// Any error from [`crate::decode_frame`] means the byte stream is desynchronised;
/// the connection must be dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ProtoError {
    #[error("truncated input: need at least {needed} bytes, got {got}")]
    Truncated { needed: usize, got: usize },
    #[error("invalid length: expected {expected} bytes, got {got}")]
    InvalidLength { expected: usize, got: usize },
    #[error("invalid magic bytes {0:02X?}")]
    BadMagic([u8; 2]),
    #[error("unsupported protocol version {0}")]
    UnsupportedVersion(u8),
    #[error("payload length {0} exceeds maximum {MAX_PAYLOAD_LEN}")]
    PayloadTooLarge(usize),
    #[error("invalid value {value} for field `{field}`")]
    InvalidField { field: &'static str, value: i64 },
}
