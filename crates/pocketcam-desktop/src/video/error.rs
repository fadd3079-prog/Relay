use thiserror::Error;

/// Errors in desktop H.264 decoding and virtual camera output.
#[derive(Debug, Error)]
pub enum VideoError {
    #[error("openh264 decoder error: {0}")]
    OpenH264(#[from] openh264::Error),
    #[error("media foundation error: {0}")]
    MediaFoundation(String),
    #[error("invalid decoded frame dimensions {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("virtual camera busy: another writer owns the queue")]
    VirtualCamBusy,
    #[error("virtual camera error: {0}")]
    VirtualCam(String),
}
