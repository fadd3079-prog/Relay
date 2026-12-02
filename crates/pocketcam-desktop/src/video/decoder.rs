use openh264::decoder::{Decoder as OpenH264Core, DecoderConfig as OpenH264Config};
use openh264::formats::YUVSource;
use pocketcam_proto::VideoFrameKind;

use super::VideoError;
use super::frame::{VideoFrame, i420_to_nv12};
#[cfg(target_os = "windows")]
use super::mf_decoder::{MfAccelMode, MfH264Decoder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderBackend {
    MediaFoundationD3D11,
    MediaFoundationSoftware,
    OpenH264,
}

impl DecoderBackend {
    pub const fn label(self) -> &'static str {
        match self {
            Self::MediaFoundationD3D11 => "MF D3D11VA",
            Self::MediaFoundationSoftware => "MF H.264",
            Self::OpenH264 => "OpenH264",
        }
    }
}

enum InnerDecoder {
    #[cfg(target_os = "windows")]
    MediaFoundation(MfH264Decoder),
    OpenH264(Box<OpenH264Core>),
}

/// Unified H.264 Annex-B decoder that probes hardware acceleration on Windows and
/// falls back deterministically to OpenH264 when needed.
pub struct H264Decoder {
    inner: InnerDecoder,
    sps_pps_cache: Vec<u8>,
    nal_scratch: Vec<u8>,
    needs_config_prepend: bool,
}

impl H264Decoder {
    pub fn new() -> Result<Self, VideoError> {
        #[cfg(target_os = "windows")]
        let inner = match MfH264Decoder::new() {
            Ok(mf) => InnerDecoder::MediaFoundation(mf),
            Err(err) => {
                log::warn!("Media Foundation H.264 unavailable ({err}); using OpenH264 fallback");
                InnerDecoder::OpenH264(Box::new(new_openh264()?))
            }
        };

        #[cfg(not(target_os = "windows"))]
        let inner = InnerDecoder::OpenH264(Box::new(new_openh264()?));

        Ok(Self {
            inner,
            sps_pps_cache: Vec::with_capacity(512),
            nal_scratch: Vec::with_capacity(512 * 1024),
            needs_config_prepend: true,
        })
    }

    /// Creates a software OpenH264 decoder explicitly (useful for deterministic testing).
    pub fn new_software() -> Result<Self, VideoError> {
        Ok(Self {
            inner: InnerDecoder::OpenH264(Box::new(new_openh264()?)),
            sps_pps_cache: Vec::with_capacity(512),
            nal_scratch: Vec::with_capacity(512 * 1024),
            needs_config_prepend: true,
        })
    }

    pub fn backend(&self) -> DecoderBackend {
        match &self.inner {
            #[cfg(target_os = "windows")]
            InnerDecoder::MediaFoundation(mf) => match mf.accel_mode() {
                MfAccelMode::D3D11Hardware => DecoderBackend::MediaFoundationD3D11,
                MfAccelMode::SoftwareMft => DecoderBackend::MediaFoundationSoftware,
            },
            InnerDecoder::OpenH264(_) => DecoderBackend::OpenH264,
        }
    }

    pub fn reset(&mut self) -> Result<(), VideoError> {
        self.needs_config_prepend = true;
        match &mut self.inner {
            #[cfg(target_os = "windows")]
            InnerDecoder::MediaFoundation(mf) => mf.reset(),
            InnerDecoder::OpenH264(dec) => {
                **dec = new_openh264()?;
                Ok(())
            }
        }
    }

    /// Decodes an incoming Annex-B packet into `frame` (populating both NV12 & RGBA8).
    /// Returns `Ok(true)` if a new picture was decoded, `Ok(false)` for config/buffering packets.
    pub fn decode_packet(
        &mut self,
        kind: VideoFrameKind,
        data: &[u8],
        timestamp_us: u32,
        frame: &mut VideoFrame,
    ) -> Result<bool, VideoError> {
        if data.is_empty() {
            return Ok(false);
        }

        if kind == VideoFrameKind::Config {
            self.sps_pps_cache.clear();
            self.sps_pps_cache.extend_from_slice(data);
            self.needs_config_prepend = false;
            return decode_inner(&mut self.inner, data, timestamp_us, frame);
        }

        // Prepend cached SPS/PPS to the first keyframe after startup or decoder fallback.
        let payload = if kind == VideoFrameKind::Keyframe
            && self.needs_config_prepend
            && !self.sps_pps_cache.is_empty()
        {
            self.nal_scratch.clear();
            self.nal_scratch.extend_from_slice(&self.sps_pps_cache);
            self.nal_scratch.extend_from_slice(data);
            self.needs_config_prepend = false;
            &self.nal_scratch[..]
        } else {
            data
        };

        match decode_inner(&mut self.inner, payload, timestamp_us, frame) {
            Ok(produced) => Ok(produced),
            Err(err) => {
                // If Windows hardware MFT rejects a mid-stream parameter change, swap cleanly to OpenH264.
                #[cfg(target_os = "windows")]
                if matches!(self.inner, InnerDecoder::MediaFoundation(_)) {
                    log::warn!("MF decoder failed ({err}), falling back to OpenH264");
                    self.inner = InnerDecoder::OpenH264(Box::new(new_openh264()?));
                    if !self.sps_pps_cache.is_empty() {
                        let _ =
                            decode_inner(&mut self.inner, &self.sps_pps_cache, timestamp_us, frame);
                    }
                    return decode_inner(&mut self.inner, payload, timestamp_us, frame);
                }
                Err(err)
            }
        }
    }
}

fn decode_inner(
    inner: &mut InnerDecoder,
    annex_b: &[u8],
    timestamp_us: u32,
    frame: &mut VideoFrame,
) -> Result<bool, VideoError> {
    match inner {
        #[cfg(target_os = "windows")]
        InnerDecoder::MediaFoundation(mf) => mf.decode(annex_b, timestamp_us, frame),
        InnerDecoder::OpenH264(dec) => decode_openh264(dec, annex_b, timestamp_us, frame),
    }
}

fn new_openh264() -> Result<OpenH264Core, VideoError> {
    let cfg = OpenH264Config::default();
    Ok(OpenH264Core::with_api_config(
        openh264::OpenH264API::from_source(),
        cfg,
    )?)
}

fn decode_openh264(
    dec: &mut OpenH264Core,
    annex_b: &[u8],
    timestamp_us: u32,
    frame: &mut VideoFrame,
) -> Result<bool, VideoError> {
    let mut produced = false;
    for nal in openh264::nal_units(annex_b) {
        let Some(yuv) = dec.decode(nal)? else {
            continue;
        };
        let (w, h) = yuv.dimensions();
        if w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
            return Err(VideoError::InvalidDimensions {
                width: w as u32,
                height: h as u32,
            });
        }
        frame.resize_planes(w as u32, h as u32);
        frame.timestamp_us = timestamp_us;
        i420_to_nv12(
            yuv.y(),
            yuv.u(),
            yuv.v(),
            yuv.strides(),
            w,
            h,
            &mut frame.nv12,
        );
        yuv.write_rgba8(&mut frame.rgba);
        frame.generation = frame.generation.wrapping_add(1);
        produced = true;
    }
    Ok(produced)
}
