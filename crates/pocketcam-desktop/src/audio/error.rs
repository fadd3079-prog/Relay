use std::fmt;

use thiserror::Error;

/// Errors in the desktop audio subsystem.
#[derive(Debug, Error)]
pub enum AudioError {
    #[error("opus codec error: {0}")]
    Opus(#[from] opus::Error),
    #[error("audio host/device error: {0}")]
    Device(String),
    #[error("no suitable output audio device found")]
    NoOutputDevice,
    #[error("output stream build/play failed: {0}")]
    Stream(String),
    #[error("decoded frame buffer too small: need at least {needed}, got {got}")]
    BufferTooSmall { needed: usize, got: usize },
}

impl AudioError {
    pub(crate) fn device(err: impl fmt::Display) -> Self {
        Self::Device(err.to_string())
    }

    pub(crate) fn stream(err: impl fmt::Display) -> Self {
        Self::Stream(err.to_string())
    }
}
