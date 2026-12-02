use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use rtrb::Consumer;

use super::{AudioError, SAMPLE_RATE};

/// Maximum buffered audio ahead of the output callback (~80 ms @ 48 kHz) before dropping oldest
/// samples to absorb clock drift without letting latency grow unbounded.
const MAX_JITTER_BUFFER_SAMPLES: usize = 3840;
/// Trim back down to ~20 ms when drift exceeds `MAX_JITTER_BUFFER_SAMPLES`.
const TARGET_JITTER_BUFFER_SAMPLES: usize = 960;

/// Metadata for an enumerated host audio output device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_virtual_hint: bool,
}

pub fn list_output_devices() -> Result<Vec<AudioDeviceInfo>, AudioError> {
    let host = cpal::default_host();
    let default_id = host.default_output_device().and_then(|d| d.id().ok());
    let devices = host.output_devices().map_err(AudioError::device)?;

    let mut list = Vec::new();
    for dev in devices {
        let Ok(id) = dev.id() else { continue };
        let name = dev
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| dev.to_string());
        let id_str = format!("{id:?}");
        let is_default = default_id.as_ref().is_some_and(|d| d == &id);
        let lower = name.to_ascii_lowercase();
        let is_virtual_hint = lower.contains("cable input")
            || lower.contains("vb-audio")
            || lower.contains("pocketcam")
            || lower.contains("blackhole")
            || lower.contains("virtual");
        list.push(AudioDeviceInfo {
            id: id_str,
            name,
            is_default,
            is_virtual_hint,
        });
    }
    Ok(list)
}

/// Active `cpal` output stream reading 48 kHz mono `f32` samples from a lock-free `rtrb` consumer.
pub struct AudioOutputStream {
    _stream: Stream,
    device_name: String,
    sample_rate: u32,
    channels: u16,
    underruns: Arc<AtomicU64>,
    dropped_drift: Arc<AtomicU64>,
}

impl AudioOutputStream {
    /// Opens an output stream targeting `preferred_device_name` (substring or exact match),
    /// falling back to a virtual cable (`CABLE Input`) if `preferred_device_name` is `None`,
    /// and finally to the system default output device.
    pub fn start(
        preferred_device_name: Option<&str>,
        consumer: Consumer<f32>,
    ) -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let device =
            select_device(&host, preferred_device_name).ok_or(AudioError::NoOutputDevice)?;
        let device_name = device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| device.to_string());

        let (config, sample_format) = choose_output_config(&device)?;
        let sample_rate = config.sample_rate;
        let channels = config.channels;
        let underruns = Arc::new(AtomicU64::new(0));
        let dropped_drift = Arc::new(AtomicU64::new(0));

        let err_cb = |err: cpal::Error| {
            log::error!("cpal output stream error: {err}");
        };

        let mut reader = RingResampler::new(
            consumer,
            sample_rate,
            Arc::clone(&underruns),
            Arc::clone(&dropped_drift),
        );

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                config,
                move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    fill_f32(out, channels as usize, &mut reader);
                },
                err_cb,
                None,
            ),
            SampleFormat::I16 => device.build_output_stream(
                config,
                move |out: &mut [i16], _: &cpal::OutputCallbackInfo| {
                    fill_i16(out, channels as usize, &mut reader);
                },
                err_cb,
                None,
            ),
            other => {
                return Err(AudioError::Stream(format!(
                    "unsupported sample format: {other:?}"
                )));
            }
        }
        .map_err(AudioError::stream)?;

        stream.play().map_err(AudioError::stream)?;

        Ok(Self {
            _stream: stream,
            device_name,
            sample_rate,
            channels,
            underruns,
            dropped_drift,
        })
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn dropped_drift_samples(&self) -> u64 {
        self.dropped_drift.load(Ordering::Relaxed)
    }
}

fn select_device(host: &cpal::Host, preferred: Option<&str>) -> Option<cpal::Device> {
    if let Some(target) = preferred {
        if let Ok(mut devs) = host.output_devices()
            && let Some(found) = devs.find(|d| {
                let name = d
                    .description()
                    .map(|desc| desc.name().to_owned())
                    .unwrap_or_else(|_| d.to_string());
                name == target
                    || name
                        .to_ascii_lowercase()
                        .contains(&target.to_ascii_lowercase())
            })
        {
            return Some(found);
        }
    } else if let Ok(mut devs) = host.output_devices() {
        // Prefer VB-Cable / PocketCam virtual mic automatically when available.
        if let Some(virt) = devs.find(|d| {
            let name = d
                .description()
                .map(|desc| desc.name().to_owned())
                .unwrap_or_else(|_| d.to_string());
            let low = name.to_ascii_lowercase();
            low.contains("cable input") || low.contains("pocketcam")
        }) {
            return Some(virt);
        }
    }
    host.default_output_device()
}

fn choose_output_config(device: &cpal::Device) -> Result<(StreamConfig, SampleFormat), AudioError> {
    let default_cfg = device.default_output_config().map_err(AudioError::device)?;
    let default_fmt = default_cfg.sample_format();

    // Try 48 kHz mono/stereo f32 first from supported ranges to avoid resampling.
    if let Ok(ranges) = device.supported_output_configs() {
        let mut best: Option<(StreamConfig, SampleFormat, i32)> = None;
        for range in ranges {
            let fmt = range.sample_format();
            if !matches!(fmt, SampleFormat::F32 | SampleFormat::I16) {
                continue;
            }
            if range.channels() != 1 && range.channels() != 2 {
                continue;
            }
            if range.min_sample_rate() <= SAMPLE_RATE && SAMPLE_RATE <= range.max_sample_rate() {
                let mut score = 0;
                if fmt == SampleFormat::F32 {
                    score += 10;
                }
                if range.channels() == 1 {
                    score += 5;
                }
                if best.as_ref().is_none_or(|b| score > b.2) {
                    let cfg = range.with_sample_rate(SAMPLE_RATE).into();
                    best = Some((cfg, fmt, score));
                }
            }
        }
        if let Some((cfg, fmt, _)) = best {
            return Ok((cfg, fmt));
        }
    }

    let fmt = if matches!(default_fmt, SampleFormat::F32 | SampleFormat::I16) {
        default_fmt
    } else {
        SampleFormat::F32
    };
    Ok((default_cfg.into(), fmt))
}

/// Lock-free consumer + zero-alloc linear resampler for mismatched output device sample rates.
struct RingResampler {
    consumer: Consumer<f32>,
    step: f64,
    phase: f64,
    cur: f32,
    next: f32,
    primed: bool,
    underruns: Arc<AtomicU64>,
    dropped_drift: Arc<AtomicU64>,
}

impl RingResampler {
    fn new(
        consumer: Consumer<f32>,
        out_sample_rate: u32,
        underruns: Arc<AtomicU64>,
        dropped_drift: Arc<AtomicU64>,
    ) -> Self {
        Self {
            consumer,
            step: SAMPLE_RATE as f64 / out_sample_rate.max(1) as f64,
            phase: 0.0,
            cur: 0.0,
            next: 0.0,
            primed: false,
            underruns,
            dropped_drift,
        }
    }

    fn trim_drift(&mut self) {
        let slots = self.consumer.slots();
        if slots > MAX_JITTER_BUFFER_SAMPLES {
            let to_drop = slots - TARGET_JITTER_BUFFER_SAMPLES;
            if let Ok(chunk) = self.consumer.read_chunk(to_drop) {
                let dropped = chunk.len();
                chunk.commit_all();
                self.dropped_drift
                    .fetch_add(dropped as u64, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    fn next_sample(&mut self) -> f32 {
        // Fast path: exact 48 kHz -> 1:1 pop with zero interpolation overhead.
        if (self.step - 1.0).abs() < f64::EPSILON {
            if let Ok(s) = self.consumer.pop() {
                return s;
            }
            self.underruns.fetch_add(1, Ordering::Relaxed);
            return 0.0;
        }

        if !self.primed {
            match (self.consumer.pop(), self.consumer.pop()) {
                (Ok(a), Ok(b)) => {
                    self.cur = a;
                    self.next = b;
                    self.primed = true;
                }
                _ => {
                    self.underruns.fetch_add(1, Ordering::Relaxed);
                    return 0.0;
                }
            }
        }

        let frac = self.phase as f32;
        let out = self.cur + (self.next - self.cur) * frac;
        self.phase += self.step;
        while self.phase >= 1.0 {
            self.phase -= 1.0;
            self.cur = self.next;
            match self.consumer.pop() {
                Ok(s) => self.next = s,
                Err(_) => {
                    self.next = 0.0;
                    self.underruns.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        out
    }
}

fn fill_f32(out: &mut [f32], channels: usize, reader: &mut RingResampler) {
    reader.trim_drift();
    for frame in out.chunks_exact_mut(channels.max(1)) {
        let s = reader.next_sample();
        for ch in frame {
            *ch = s;
        }
    }
}

fn fill_i16(out: &mut [i16], channels: usize, reader: &mut RingResampler) {
    reader.trim_drift();
    for frame in out.chunks_exact_mut(channels.max(1)) {
        let s = (reader.next_sample().clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        for ch in frame {
            *ch = s;
        }
    }
}
