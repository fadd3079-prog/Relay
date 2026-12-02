pub mod decoder;
pub mod dsp;
pub mod error;
pub mod output;

use std::sync::Arc;

use pocketcam_proto::FrameDuration;
use rtrb::{Consumer, Producer, RingBuffer};

pub use decoder::OpusAudioDecoder;
pub use dsp::{
    AudioControls, AudioDsp, GAIN_DB_MAX, GAIN_DB_MIN, GATE_THRESHOLD_DB_MAX,
    GATE_THRESHOLD_DB_MIN, LIMITER_CEILING_LINEAR,
};
pub use error::AudioError;
pub use output::{AudioDeviceInfo, AudioOutputStream, list_output_devices};

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES_10MS: usize = 480;
pub const MAX_OPUS_FRAME_SAMPLES: usize = 960;

/// ~200 ms SPSC ring buffer capacity (48 kHz mono).
pub const AUDIO_RING_CAPACITY: usize = 9_600;

/// Combined Opus decode -> RNNoise/Gate/Gain/Limiter DSP -> lock-free `rtrb` producer.
///
/// Pre-allocates all intermediate buffers at construction time so [`Self::push_opus_packet`]
/// performs zero heap allocations.
pub struct AudioPipeline {
    decoder: OpusAudioDecoder,
    dsp: AudioDsp,
    controls: Arc<AudioControls>,
    producer: Producer<f32>,
    pcm_scratch: [f32; MAX_OPUS_FRAME_SAMPLES],
}

impl AudioPipeline {
    /// Creates an audio processing pipeline and returns the paired `rtrb::Consumer<f32>`
    /// for the output backend (`cpal` or Linux PipeWire).
    pub fn new(controls: Arc<AudioControls>) -> Result<(Self, Consumer<f32>), AudioError> {
        let decoder = OpusAudioDecoder::new()?;
        let dsp = AudioDsp::new();
        let (producer, consumer) = RingBuffer::new(AUDIO_RING_CAPACITY);
        Ok((
            Self {
                decoder,
                dsp,
                controls,
                producer,
                pcm_scratch: [0.0; MAX_OPUS_FRAME_SAMPLES],
            },
            consumer,
        ))
    }

    /// Decodes an incoming Opus packet, runs the active DSP mode, and pushes processed
    /// samples into the lock-free output ring buffer.
    pub fn push_opus_packet(
        &mut self,
        duration: FrameDuration,
        opus_packet: &[u8],
    ) -> Result<usize, AudioError> {
        let expected_max = match duration {
            FrameDuration::Ms10 => FRAME_SAMPLES_10MS,
            FrameDuration::Ms20 => MAX_OPUS_FRAME_SAMPLES,
        };
        let decoded = self.decoder.decode(opus_packet, &mut self.pcm_scratch)?;
        let usable = decoded.min(expected_max);
        let producer = &mut self.producer;
        self.dsp
            .process(&self.pcm_scratch[..usable], &self.controls, |frame| {
                push_frame_lossy(producer, frame);
            });
        Ok(usable)
    }

    /// Runs Packet Loss Concealment for one 10 ms missing packet.
    pub fn push_plc(&mut self) -> Result<usize, AudioError> {
        let decoded = self
            .decoder
            .decode_plc(&mut self.pcm_scratch[..FRAME_SAMPLES_10MS])?;
        let producer = &mut self.producer;
        self.dsp
            .process(&self.pcm_scratch[..decoded], &self.controls, |frame| {
                push_frame_lossy(producer, frame);
            });
        Ok(decoded)
    }

    pub fn reset(&mut self) -> Result<(), AudioError> {
        self.decoder.reset()?;
        self.dsp.reset();
        self.controls.store_peak_vu(0.0);
        Ok(())
    }

    pub fn controls(&self) -> &Arc<AudioControls> {
        &self.controls
    }
}

/// Pushes a 480-sample frame into the SPSC ring buffer without blocking.
/// If the consumer is lagging and the ring is full, drops samples rather than blocking
/// the network receiver thread.
fn push_frame_lossy(producer: &mut Producer<f32>, frame: &[f32; FRAME_SAMPLES_10MS]) {
    let avail = producer.slots().min(frame.len());
    if avail == 0 {
        return;
    }
    if let Ok(mut chunk) = producer.write_chunk(avail) {
        let (first, second) = chunk.as_mut_slices();
        let n1 = first.len();
        first.copy_from_slice(&frame[..n1]);
        if !second.is_empty() {
            second.copy_from_slice(&frame[n1..n1 + second.len()]);
        }
        chunk.commit_all();
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use opus::{Application, Channels, Encoder};
    use pocketcam_proto::AudioDspMode;

    use super::*;
    use crate::audio::dsp::{db_to_linear, linear_to_db, soft_limit};

    fn sine_48k(freq_hz: f32, amp: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (TAU * freq_hz * (i as f32) / SAMPLE_RATE as f32).sin() * amp)
            .collect()
    }

    #[test]
    fn opus_encode_decode_10ms_and_20ms_roundtrip() {
        let mut enc = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip).unwrap();
        let mut dec = OpusAudioDecoder::new().unwrap();
        let mut pkt = [0u8; 512];
        let mut out = [0.0f32; MAX_OPUS_FRAME_SAMPLES];

        for samples in [FRAME_SAMPLES_10MS, MAX_OPUS_FRAME_SAMPLES] {
            let pcm = sine_48k(440.0, 0.5, samples);
            let encoded_len = enc.encode_float(&pcm, &mut pkt).unwrap();
            let decoded_len = dec.decode(&pkt[..encoded_len], &mut out).unwrap();
            assert_eq!(decoded_len, samples);
        }
    }

    #[test]
    fn dsp_accumulator_handles_partial_and_multi_frame_chunks() {
        let controls = AudioControls::new();
        controls.set_dsp_mode(AudioDspMode::Raw);
        let mut dsp = AudioDsp::new();
        let input = sine_48k(440.0, 0.4, 1000);

        let mut emitted = 0usize;
        let mut out = Vec::new();
        dsp.process(&input[..200], &controls, |f| {
            emitted += 1;
            out.extend_from_slice(f);
        });
        assert_eq!(emitted, 0);

        dsp.process(&input[200..], &controls, |f| {
            emitted += 1;
            out.extend_from_slice(f);
        });
        // 1000 samples -> 2 complete 480-sample frames (960 samples), 40 held in accumulator.
        assert_eq!(emitted, 2);
        assert_eq!(out.len(), 960);
        for (a, b) in out.iter().zip(input[..960].iter()) {
            assert!((a - b).abs() < 1e-6);
        }
    }

    #[test]
    fn dsp_clean_and_studio_modes_denoise_and_limit() {
        let controls = AudioControls::new();
        let mut dsp = AudioDsp::new();

        // High-amplitude burst exceeding 0 dBFS after +12 dB gain -> Studio soft limiter must cap < -0.5 dBFS.
        controls.set_dsp_mode(AudioDspMode::Studio);
        controls.set_gain_db(12.0);
        controls.set_gate_threshold_db(-60.0);

        let loud = sine_48k(300.0, 0.9, FRAME_SAMPLES_10MS * 4);
        let mut max_out = 0.0f32;
        dsp.process(&loud, &controls, |frame| {
            for &s in frame {
                max_out = max_out.max(s.abs());
            }
        });
        assert!(
            max_out <= LIMITER_CEILING_LINEAR + 1e-6,
            "peak {max_out} exceeded limiter ceiling {LIMITER_CEILING_LINEAR}"
        );
        assert!(controls.peak_vu() > 0.5);

        // Clean mode with 0 dB gain should process without NaNs or runaway values.
        controls.set_dsp_mode(AudioDspMode::Clean);
        controls.set_gain_db(0.0);
        dsp.process(&loud, &controls, |frame| {
            assert!(frame.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        });
    }

    #[test]
    fn studio_noise_gate_attenuates_silence_and_opens_for_speech() {
        let controls = AudioControls::new();
        controls.set_dsp_mode(AudioDspMode::Studio);
        controls.set_gate_threshold_db(-20.0);
        let mut dsp = AudioDsp::new();

        // Feed quiet noise well below -20 dB for ~150 ms so release closes.
        let quiet = vec![0.001f32; FRAME_SAMPLES_10MS * 15];
        let mut last_quiet_rms = 1.0f32;
        dsp.process(&quiet, &controls, |frame| {
            let sq: f32 = frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32;
            last_quiet_rms = sq.sqrt();
        });
        assert!(
            last_quiet_rms < 1e-4,
            "expected gate closed, got rms {last_quiet_rms}"
        );

        // Feed loud tone above -20 dB for 40 ms so fast 5 ms attack opens gate.
        let loud = sine_48k(440.0, 0.5, FRAME_SAMPLES_10MS * 4);
        let mut last_loud_rms = 0.0f32;
        dsp.process(&loud, &controls, |frame| {
            let sq: f32 = frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32;
            last_loud_rms = sq.sqrt();
        });
        assert!(
            last_loud_rms > 0.05,
            "expected gate open, got rms {last_loud_rms}"
        );
    }

    #[test]
    fn mute_zeros_output_and_vu() {
        let controls = AudioControls::new();
        controls.set_dsp_mode(AudioDspMode::Raw);
        controls.set_muted(true);
        let mut dsp = AudioDsp::new();

        let loud = sine_48k(440.0, 0.8, FRAME_SAMPLES_10MS);
        let mut frames = 0;
        dsp.process(&loud, &controls, |frame| {
            frames += 1;
            assert!(frame.iter().all(|&s| s == 0.0));
        });
        assert_eq!(frames, 1);
        assert_eq!(controls.peak_vu(), 0.0);
    }

    #[test]
    fn pipeline_opus_to_ring_buffer_end_to_end() {
        let controls = Arc::new(AudioControls::new());
        controls.set_dsp_mode(AudioDspMode::Clean);
        let (mut pipeline, mut consumer) = AudioPipeline::new(Arc::clone(&controls)).unwrap();

        let mut enc = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip).unwrap();
        let pcm = sine_48k(440.0, 0.4, MAX_OPUS_FRAME_SAMPLES);
        let mut pkt = [0u8; 512];
        let len = enc.encode_float(&pcm, &mut pkt).unwrap();

        let produced = pipeline
            .push_opus_packet(FrameDuration::Ms20, &pkt[..len])
            .unwrap();
        assert_eq!(produced, MAX_OPUS_FRAME_SAMPLES);
        assert_eq!(consumer.slots(), MAX_OPUS_FRAME_SAMPLES);

        let mut popped = 0;
        while consumer.pop().is_ok() {
            popped += 1;
        }
        assert_eq!(popped, MAX_OPUS_FRAME_SAMPLES);
    }

    #[test]
    fn soft_limiter_stays_under_minus_half_dbfs() {
        assert!((linear_to_db(LIMITER_CEILING_LINEAR) - (-0.5)).abs() < 1e-4);
        assert!(soft_limit(10.0) < LIMITER_CEILING_LINEAR);
        assert!(soft_limit(-10.0) > -LIMITER_CEILING_LINEAR);
        assert!((soft_limit(0.1) - 0.1).abs() < 1e-6);
        assert!((db_to_linear(0.0) - 1.0).abs() < 1e-6);
    }
}
