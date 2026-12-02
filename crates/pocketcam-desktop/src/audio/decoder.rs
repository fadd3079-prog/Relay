use opus::{Channels, Decoder};

use super::{AudioError, MAX_OPUS_FRAME_SAMPLES, SAMPLE_RATE};

/// Stateless-interface wrapper around a 48 kHz mono Opus decoder.
pub struct OpusAudioDecoder {
    inner: Decoder,
}

impl OpusAudioDecoder {
    pub fn new() -> Result<Self, AudioError> {
        let inner = Decoder::new(SAMPLE_RATE, Channels::Mono)?;
        Ok(Self { inner })
    }

    /// Decodes one Opus packet into `out` (`f32` normalized `-1.0..=1.0`).
    ///
    /// Returns the number of decoded samples per channel (480 for 10 ms, 960 for 20 ms).
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<usize, AudioError> {
        if out.len() < MAX_OPUS_FRAME_SAMPLES {
            return Err(AudioError::BufferTooSmall {
                needed: MAX_OPUS_FRAME_SAMPLES,
                got: out.len(),
            });
        }
        Ok(self.inner.decode_float(packet, out, false)?)
    }

    /// Generates Packet Loss Concealment (PLC) samples into `out`.
    pub fn decode_plc(&mut self, out: &mut [f32]) -> Result<usize, AudioError> {
        if out.is_empty() {
            return Err(AudioError::BufferTooSmall { needed: 1, got: 0 });
        }
        Ok(self.inner.decode_float(&[], out, false)?)
    }

    /// Resets internal decoder state (e.g., on reconnect or mode transition).
    pub fn reset(&mut self) -> Result<(), AudioError> {
        self.inner.reset_state()?;
        Ok(())
    }
}
