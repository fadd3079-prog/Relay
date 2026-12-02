use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};

use nnnoiseless::DenoiseState;
use pocketcam_proto::AudioDspMode;

use super::{FRAME_SAMPLES_10MS, SAMPLE_RATE};

/// RNNoise operates in 16-bit PCM float scale `[-32768.0, 32767.0]`.
const RNNOISE_SCALE: f32 = 32_768.0;

/// Soft limiter ceiling: -0.5 dBFS = 10^(-0.5 / 20).
pub const LIMITER_CEILING_LINEAR: f32 = 0.944_060_86;
const LIMITER_KNEE_LINEAR: f32 = LIMITER_CEILING_LINEAR * 0.72;

pub const GAIN_DB_MIN: f32 = -24.0;
pub const GAIN_DB_MAX: f32 = 24.0;
pub const GATE_THRESHOLD_DB_MIN: f32 = -60.0;
pub const GATE_THRESHOLD_DB_MAX: f32 = -10.0;

const GATE_ATTACK_SEC: f32 = 0.005;
const GATE_RELEASE_SEC: f32 = 0.080;

/// Lock-free atomic parameters shared between the UI thread and the audio DSP loop.
pub struct AudioControls {
    dsp_mode: AtomicU8,
    muted: AtomicBool,
    gain_db_x10: AtomicI32,
    gate_threshold_db_x10: AtomicI32,
    peak_vu_bits: AtomicU32,
}

impl Default for AudioControls {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioControls {
    pub fn new() -> Self {
        Self {
            dsp_mode: AtomicU8::new(encode_dsp_mode(AudioDspMode::Clean)),
            muted: AtomicBool::new(false),
            gain_db_x10: AtomicI32::new(0),
            gate_threshold_db_x10: AtomicI32::new(-450),
            peak_vu_bits: AtomicU32::new(0.0f32.to_bits()),
        }
    }

    pub fn dsp_mode(&self) -> AudioDspMode {
        decode_dsp_mode(self.dsp_mode.load(Ordering::Relaxed))
    }

    pub fn set_dsp_mode(&self, mode: AudioDspMode) {
        self.dsp_mode
            .store(encode_dsp_mode(mode), Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn gain_db(&self) -> f32 {
        self.gain_db_x10.load(Ordering::Relaxed) as f32 / 10.0
    }

    pub fn set_gain_db(&self, db: f32) {
        let clamped = db.clamp(GAIN_DB_MIN, GAIN_DB_MAX);
        self.gain_db_x10
            .store((clamped * 10.0).round() as i32, Ordering::Relaxed);
    }

    pub fn gate_threshold_db(&self) -> f32 {
        self.gate_threshold_db_x10.load(Ordering::Relaxed) as f32 / 10.0
    }

    pub fn set_gate_threshold_db(&self, db: f32) {
        let clamped = db.clamp(GATE_THRESHOLD_DB_MIN, GATE_THRESHOLD_DB_MAX);
        self.gate_threshold_db_x10
            .store((clamped * 10.0).round() as i32, Ordering::Relaxed);
    }

    /// Latest processed linear peak amplitude in `0.0..=1.0`.
    pub fn peak_vu(&self) -> f32 {
        f32::from_bits(self.peak_vu_bits.load(Ordering::Relaxed))
    }

    pub(crate) fn store_peak_vu(&self, peak: f32) {
        self.peak_vu_bits
            .store(peak.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
}

const fn encode_dsp_mode(mode: AudioDspMode) -> u8 {
    match mode {
        AudioDspMode::Raw => 0,
        AudioDspMode::Clean => 1,
        AudioDspMode::Studio => 2,
    }
}

const fn decode_dsp_mode(v: u8) -> AudioDspMode {
    match v {
        0 => AudioDspMode::Raw,
        2 => AudioDspMode::Studio,
        _ => AudioDspMode::Clean,
    }
}

/// Zero-allocation real-time DSP chain operating on fixed 480-sample (10 ms) frames.
pub struct AudioDsp {
    denoiser: Box<DenoiseState<'static>>,
    accum: [f32; FRAME_SAMPLES_10MS],
    accum_len: usize,
    rnnoise_in: [f32; FRAME_SAMPLES_10MS],
    rnnoise_out: [f32; FRAME_SAMPLES_10MS],
    frame_out: [f32; FRAME_SAMPLES_10MS],
    gate_env: f32,
    attack_coeff: f32,
    release_coeff: f32,
}

impl Default for AudioDsp {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDsp {
    pub fn new() -> Self {
        let sr = SAMPLE_RATE as f32;
        Self {
            denoiser: DenoiseState::new(),
            accum: [0.0; FRAME_SAMPLES_10MS],
            accum_len: 0,
            rnnoise_in: [0.0; FRAME_SAMPLES_10MS],
            rnnoise_out: [0.0; FRAME_SAMPLES_10MS],
            frame_out: [0.0; FRAME_SAMPLES_10MS],
            gate_env: 1.0,
            attack_coeff: (-1.0 / (GATE_ATTACK_SEC * sr)).exp(),
            release_coeff: (-1.0 / (GATE_RELEASE_SEC * sr)).exp(),
        }
    }

    pub fn reset(&mut self) {
        self.accum_len = 0;
        self.gate_env = 1.0;
        // Re-initialize DenoiseState in place via pre-allocated model default?
        // Only called on explicit reset/mode stop, not per frame.
        self.denoiser = DenoiseState::new();
    }

    /// Accumulates arbitrary-length 48 kHz mono samples into 480-sample blocks and
    /// invokes `emit` with each processed 480-sample frame.
    pub fn process(
        &mut self,
        input: &[f32],
        controls: &AudioControls,
        mut emit: impl FnMut(&[f32; FRAME_SAMPLES_10MS]),
    ) {
        let mut offset = 0;
        while offset < input.len() {
            if self.accum_len == 0 && input.len() - offset >= FRAME_SAMPLES_10MS {
                let block = &input[offset..offset + FRAME_SAMPLES_10MS];
                self.process_block(block, controls);
                emit(&self.frame_out);
                offset += FRAME_SAMPLES_10MS;
            } else {
                let needed = FRAME_SAMPLES_10MS - self.accum_len;
                let copy = needed.min(input.len() - offset);
                self.accum[self.accum_len..self.accum_len + copy]
                    .copy_from_slice(&input[offset..offset + copy]);
                self.accum_len += copy;
                offset += copy;
                if self.accum_len == FRAME_SAMPLES_10MS {
                    // Copy from accum to rnnoise_in so self isn't aliased during process_block.
                    let mut tmp = [0.0f32; FRAME_SAMPLES_10MS];
                    tmp.copy_from_slice(&self.accum);
                    self.accum_len = 0;
                    self.process_block(&tmp, controls);
                    emit(&self.frame_out);
                }
            }
        }
    }

    fn process_block(&mut self, block: &[f32], controls: &AudioControls) {
        let mode = controls.dsp_mode();
        let gain = db_to_linear(controls.gain_db());
        let muted = controls.is_muted();

        if muted {
            self.frame_out.fill(0.0);
            controls.store_peak_vu(0.0);
            return;
        }

        match mode {
            AudioDspMode::Raw => {
                for (dst, &s) in self.frame_out.iter_mut().zip(block.iter()) {
                    *dst = (s * gain).clamp(-1.0, 1.0);
                }
            }
            AudioDspMode::Clean => {
                self.run_rnnoise(block);
                for (dst, &s) in self.frame_out.iter_mut().zip(self.rnnoise_out.iter()) {
                    *dst = ((s / RNNOISE_SCALE) * gain).clamp(-1.0, 1.0);
                }
            }
            AudioDspMode::Studio => {
                self.run_rnnoise(block);
                let threshold_db = controls.gate_threshold_db();
                let mut sum_sq = 0.0f32;
                for (dst, &s) in self.frame_out.iter_mut().zip(self.rnnoise_out.iter()) {
                    let norm = s / RNNOISE_SCALE;
                    sum_sq += norm * norm;
                    *dst = norm;
                }
                let rms = (sum_sq / FRAME_SAMPLES_10MS as f32).sqrt();
                let rms_db = linear_to_db(rms);
                let target_gate = if rms_db >= threshold_db {
                    1.0f32
                } else {
                    0.0f32
                };

                for dst in &mut self.frame_out {
                    let coeff = if target_gate > self.gate_env {
                        self.attack_coeff
                    } else {
                        self.release_coeff
                    };
                    self.gate_env = target_gate + coeff * (self.gate_env - target_gate);
                    let gated = *dst * self.gate_env * gain;
                    *dst = soft_limit(gated);
                }
            }
        }

        let mut peak = 0.0f32;
        for &s in &self.frame_out {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
        }
        controls.store_peak_vu(peak);
    }

    fn run_rnnoise(&mut self, block: &[f32]) {
        for (dst, &s) in self.rnnoise_in.iter_mut().zip(block.iter()) {
            *dst = (s * RNNOISE_SCALE).clamp(-32_768.0, 32_767.0);
        }
        let _vad_prob = self
            .denoiser
            .process_frame(&mut self.rnnoise_out, &self.rnnoise_in);
    }
}

#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

#[inline]
pub fn linear_to_db(linear: f32) -> f32 {
    20.0 * linear.max(1e-9).log10()
}

/// Smooth soft limiter guaranteeing `|out| < LIMITER_CEILING_LINEAR` (-0.5 dBFS).
#[inline]
pub fn soft_limit(x: f32) -> f32 {
    let abs = x.abs();
    if abs <= LIMITER_KNEE_LINEAR {
        return x;
    }
    let excess = abs - LIMITER_KNEE_LINEAR;
    let headroom = LIMITER_CEILING_LINEAR - LIMITER_KNEE_LINEAR;
    let compressed = LIMITER_KNEE_LINEAR + headroom * (excess / (excess + headroom));
    x.signum() * compressed
}
