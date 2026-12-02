//! PocketCam binary wire protocol (PRD §4).
//!
//! Every packet: 12-byte big-endian [`PacketHeader`] + payload. Encoders append to a
//! caller-owned `BytesMut`; decoders borrow from the input, so hot paths stay
//! allocation-free given pre-sized buffers.

mod error;
mod header;
mod payload;
mod types;

pub use error::ProtoError;
pub use header::{
    HEADER_LEN, MAGIC, MAX_PAYLOAD_LEN, PROTOCOL_VERSION, PacketHeader, decode_frame,
};
pub use payload::{
    AudioPayload, Command, NORM_COORD_MAX, Packet, Telemetry, VideoPayload, WB_KELVIN_MAX,
    WB_KELVIN_MIN, ZOOM_X100_MAX, ZOOM_X100_MIN, encode_ping,
};
pub use types::{
    AudioDspMode, CameraLens, CommandId, FocusMode, FrameDuration, MicSource, PacketType,
    StreamMode, VideoFrameKind,
};
