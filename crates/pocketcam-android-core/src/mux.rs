use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::BytesMut;
use opus::{Application, Bitrate, Channels, Encoder};
use pocketcam_proto::{
    CameraLens, FrameDuration, HEADER_LEN, PacketHeader, PacketType, ProtoError, StreamMode,
    Telemetry, VideoFrameKind,
};
use rtrb::{Consumer, Producer, RingBuffer};
use thiserror::Error;
use tokio::sync::Notify;

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_SAMPLES_10MS: usize = 480;
pub const DEFAULT_TCP_PORT: u16 = 19_877;
pub const ABSTRACT_SOCKET_NAME: &str = "pocketcam_sock";

/// 8 MB lock-free byte ring for H.264 Annex-B frames.
pub const VIDEO_RING_CAPACITY: usize = 8 * 1024 * 1024;
/// 256 KB lock-free byte ring for 10 ms Opus frames.
pub const AUDIO_RING_CAPACITY: usize = 256 * 1024;
const MAX_OPUS_PACKET_BYTES: usize = 512;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtoError),
    #[error("opus encoder error: {0}")]
    Opus(#[from] opus::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Shared sender state accessed by JNI media threads and the Tokio transport loop.
pub struct SenderState {
    stream_mode: AtomicU8,
    telemetry_dirty: AtomicBool,
    telemetry: Mutex<Telemetry>,
    video_drops: AtomicU64,
    audio_drops: AtomicU64,
    pub notify: Notify,
}

impl Default for SenderState {
    fn default() -> Self {
        Self::new()
    }
}

impl SenderState {
    pub fn new() -> Self {
        Self {
            stream_mode: AtomicU8::new(u8::from(StreamMode::Idle)),
            telemetry_dirty: AtomicBool::new(false),
            telemetry: Mutex::new(Telemetry {
                min_ev: -12,
                max_ev: 12,
                max_zoom_x100: 400,
                active_lens: CameraLens::BackMain,
                battery_pct: 100,
                temp_celsius: 30,
            }),
            video_drops: AtomicU64::new(0),
            audio_drops: AtomicU64::new(0),
            notify: Notify::new(),
        }
    }

    pub fn stream_mode(&self) -> StreamMode {
        StreamMode::try_from(self.stream_mode.load(Ordering::Acquire)).unwrap_or(StreamMode::Idle)
    }

    pub fn set_stream_mode(&self, mode: StreamMode) {
        self.stream_mode.store(u8::from(mode), Ordering::Release);
    }

    pub fn update_telemetry(&self, telemetry: Telemetry) {
        if telemetry.validate().is_err() {
            return;
        }
        if let Ok(mut guard) = self.telemetry.lock() {
            *guard = telemetry;
        }
        self.telemetry_dirty.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    pub fn mark_telemetry_dirty(&self) {
        self.telemetry_dirty.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    pub fn take_telemetry_if_dirty(&self) -> Option<Telemetry> {
        if !self.telemetry_dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        self.telemetry.lock().ok().map(|g| *g)
    }

    pub fn video_drops(&self) -> u64 {
        self.video_drops.load(Ordering::Relaxed)
    }

    pub fn audio_drops(&self) -> u64 {
        self.audio_drops.load(Ordering::Relaxed)
    }
}

/// Lock-free H.264 NAL producer owned by the Android MediaCodec callback thread.
pub struct VideoProducer {
    producer: Producer<u8>,
    state: Arc<SenderState>,
}

impl VideoProducer {
    /// Frames an Annex-B NAL unit into the pre-allocated SPSC ring without heap allocations.
    pub fn push_nal(
        &mut self,
        kind: VideoFrameKind,
        timestamp_us: u32,
        nal: &[u8],
    ) -> Result<bool, CoreError> {
        if !self.state.stream_mode().uses_camera() || nal.is_empty() {
            return Ok(false);
        }
        let pushed = write_framed_to_ring(
            &mut self.producer,
            PacketType::Video,
            timestamp_us,
            &[u8::from(kind)],
            nal,
        )?;
        if pushed {
            self.state.notify.notify_one();
        } else {
            self.state.video_drops.fetch_add(1, Ordering::Relaxed);
        }
        Ok(pushed)
    }
}

/// Lock-free PCM16 -> Opus 10 ms encoder & producer owned by the AudioRecord thread.
pub struct AudioProducer {
    encoder: Encoder,
    producer: Producer<u8>,
    state: Arc<SenderState>,
    pcm_acc: [i16; FRAME_SAMPLES_10MS],
    acc_len: usize,
    opus_out: [u8; MAX_OPUS_PACKET_BYTES],
}

impl AudioProducer {
    pub fn new(producer: Producer<u8>, state: Arc<SenderState>) -> Result<Self, CoreError> {
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip)?;
        encoder.set_bitrate(Bitrate::Bits(48_000))?;
        encoder.set_vbr(true)?;
        Ok(Self {
            encoder,
            producer,
            state,
            pcm_acc: [0; FRAME_SAMPLES_10MS],
            acc_len: 0,
            opus_out: [0; MAX_OPUS_PACKET_BYTES],
        })
    }

    pub fn reset(&mut self) {
        self.acc_len = 0;
        let _ = self.encoder.reset_state();
    }

    /// Consumes little-endian signed 16-bit PCM bytes (`AudioRecord` native format) and emits
    /// 10 ms Opus packets with zero heap allocations.
    pub fn push_pcm_le_bytes(
        &mut self,
        pcm_le: &[u8],
        base_timestamp_us: u32,
    ) -> Result<usize, CoreError> {
        if !self.state.stream_mode().uses_mic() {
            self.acc_len = 0;
            return Ok(0);
        }

        let mut emitted = 0usize;
        let mut ts_us = base_timestamp_us;
        for &pair in pcm_le.as_chunks::<2>().0 {
            self.pcm_acc[self.acc_len] = i16::from_le_bytes(pair);
            self.acc_len += 1;
            if self.acc_len == FRAME_SAMPLES_10MS {
                emitted += self.encode_accumulated_frame(ts_us)?;
                ts_us = ts_us.wrapping_add(10_000);
            }
        }
        if emitted > 0 {
            self.state.notify.notify_one();
        }
        Ok(emitted)
    }

    /// Encodes host-endian `i16` samples into 10 ms Opus packets without heap allocations.
    pub fn push_pcm_i16(
        &mut self,
        samples: &[i16],
        base_timestamp_us: u32,
    ) -> Result<usize, CoreError> {
        if !self.state.stream_mode().uses_mic() {
            self.acc_len = 0;
            return Ok(0);
        }

        let mut emitted = 0usize;
        let mut ts_us = base_timestamp_us;
        let mut offset = 0usize;
        while offset < samples.len() {
            let need = FRAME_SAMPLES_10MS - self.acc_len;
            let take = need.min(samples.len() - offset);
            self.pcm_acc[self.acc_len..self.acc_len + take]
                .copy_from_slice(&samples[offset..offset + take]);
            self.acc_len += take;
            offset += take;
            if self.acc_len == FRAME_SAMPLES_10MS {
                emitted += self.encode_accumulated_frame(ts_us)?;
                ts_us = ts_us.wrapping_add(10_000);
            }
        }
        if emitted > 0 {
            self.state.notify.notify_one();
        }
        Ok(emitted)
    }

    fn encode_accumulated_frame(&mut self, timestamp_us: u32) -> Result<usize, CoreError> {
        self.acc_len = 0;
        let encoded_len = self.encoder.encode(&self.pcm_acc, &mut self.opus_out)?;
        let pushed = write_framed_to_ring(
            &mut self.producer,
            PacketType::Audio,
            timestamp_us,
            &[u8::from(FrameDuration::Ms10)],
            &self.opus_out[..encoded_len],
        )?;
        if pushed {
            Ok(1)
        } else {
            self.state.audio_drops.fetch_add(1, Ordering::Relaxed);
            Ok(0)
        }
    }
}

/// Single-consumer packet multiplexer owned by the Tokio socket writer task.
pub struct MuxConsumer {
    video_rx: Consumer<u8>,
    audio_rx: Consumer<u8>,
}

impl MuxConsumer {
    /// Drains whole framed packets into `dst`, strictly prioritizing audio over video
    /// so voice packets jump ahead of large keyframes without interleaving mid-packet.
    pub fn drain_into(&mut self, dst: &mut BytesMut, max_bytes: usize) -> Result<usize, CoreError> {
        let mut written = 0usize;

        while written < max_bytes {
            match drain_one_packet(&mut self.audio_rx, dst)? {
                Some(n) => written += n,
                None => break,
            }
        }

        while written < max_bytes {
            match drain_one_packet(&mut self.video_rx, dst)? {
                Some(n) => written += n,
                None => break,
            }
        }

        Ok(written)
    }

    /// Discards all queued video and audio frames (e.g., on `Idle` or reconnect).
    pub fn clear(&mut self) {
        let v_slots = self.video_rx.slots();
        if v_slots > 0
            && let Ok(chunk) = self.video_rx.read_chunk(v_slots)
        {
            chunk.commit_all();
        }
        let a_slots = self.audio_rx.slots();
        if a_slots > 0
            && let Ok(chunk) = self.audio_rx.read_chunk(a_slots)
        {
            chunk.commit_all();
        }
    }

    pub fn has_pending(&self) -> bool {
        self.audio_rx.slots() >= HEADER_LEN || self.video_rx.slots() >= HEADER_LEN
    }
}

pub fn create_media_pipelines(
    state: Arc<SenderState>,
) -> Result<(VideoProducer, AudioProducer, MuxConsumer), CoreError> {
    let (video_tx, video_rx) = RingBuffer::<u8>::new(VIDEO_RING_CAPACITY);
    let (audio_tx, audio_rx) = RingBuffer::<u8>::new(AUDIO_RING_CAPACITY);

    let video = VideoProducer {
        producer: video_tx,
        state: Arc::clone(&state),
    };
    let audio = AudioProducer::new(audio_tx, state)?;
    let mux = MuxConsumer { video_rx, audio_rx };
    Ok((video, audio, mux))
}

fn write_framed_to_ring(
    producer: &mut Producer<u8>,
    packet_type: PacketType,
    timestamp_us: u32,
    prefix: &[u8],
    body: &[u8],
) -> Result<bool, CoreError> {
    let payload_len = prefix.len() + body.len();
    let header = PacketHeader::new(packet_type, timestamp_us, payload_len)?;
    let total_len = HEADER_LEN + payload_len;

    if producer.slots() < total_len {
        return Ok(false);
    }
    let Ok(mut chunk) = producer.write_chunk(total_len) else {
        return Ok(false);
    };

    let header_bytes = header.to_bytes();
    let (s1, s2) = chunk.as_mut_slices();
    let mut cursor = copy_into_ring_slices(s1, s2, 0, &header_bytes);
    cursor = copy_into_ring_slices(s1, s2, cursor, prefix);
    let _ = copy_into_ring_slices(s1, s2, cursor, body);
    chunk.commit_all();
    Ok(true)
}

fn copy_into_ring_slices(s1: &mut [u8], s2: &mut [u8], offset: usize, src: &[u8]) -> usize {
    if offset < s1.len() {
        let first_avail = s1.len() - offset;
        let first_take = src.len().min(first_avail);
        s1[offset..offset + first_take].copy_from_slice(&src[..first_take]);
        if first_take < src.len() {
            let rem = src.len() - first_take;
            s2[..rem].copy_from_slice(&src[first_take..]);
        }
    } else {
        let s2_off = offset - s1.len();
        s2[s2_off..s2_off + src.len()].copy_from_slice(src);
    }
    offset + src.len()
}

fn drain_one_packet(rx: &mut Consumer<u8>, dst: &mut BytesMut) -> Result<Option<usize>, CoreError> {
    if rx.slots() < HEADER_LEN {
        return Ok(None);
    }

    let mut hdr_bytes = [0u8; HEADER_LEN];
    let hdr_chunk = rx
        .read_chunk(HEADER_LEN)
        .map_err(|_| std::io::Error::other("rtrb header read failed"))?;
    let (h1, h2) = hdr_chunk.as_slices();
    hdr_bytes[..h1.len()].copy_from_slice(h1);
    hdr_bytes[h1.len()..].copy_from_slice(h2);
    hdr_chunk.commit_all();

    let header = PacketHeader::decode(&hdr_bytes)?;
    let plen = header.payload_len();
    if rx.slots() < plen {
        return Err(ProtoError::Truncated {
            needed: plen,
            got: rx.slots(),
        }
        .into());
    }

    let total = HEADER_LEN + plen;
    dst.reserve(total);
    dst.extend_from_slice(&hdr_bytes);

    let body_chunk = rx
        .read_chunk(plen)
        .map_err(|_| std::io::Error::other("rtrb body read failed"))?;
    let (b1, b2) = body_chunk.as_slices();
    dst.extend_from_slice(b1);
    dst.extend_from_slice(b2);
    body_chunk.commit_all();

    Ok(Some(total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use opus::Decoder;
    use pocketcam_proto::{Packet, decode_frame};

    #[test]
    fn video_and_audio_mux_prioritizes_audio_and_decodes_opus_10ms() {
        let state = Arc::new(SenderState::new());
        state.set_stream_mode(StreamMode::Hybrid);
        let (mut video, mut audio, mut mux) = create_media_pipelines(Arc::clone(&state)).unwrap();

        let nal = [0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21];
        assert!(
            video
                .push_nal(VideoFrameKind::Keyframe, 1000, &nal)
                .unwrap()
        );

        // Feed two 10 ms frames split as unaligned PCM LE chunks (300 + 660 samples).
        let mut pcm_bytes = Vec::with_capacity(960 * 2);
        for i in 0..960 {
            let s = ((i as f32 * 0.1).sin() * 12_000.0) as i16;
            pcm_bytes.extend_from_slice(&s.to_le_bytes());
        }
        assert_eq!(audio.push_pcm_le_bytes(&pcm_bytes[..600], 2000).unwrap(), 0);
        assert_eq!(audio.push_pcm_le_bytes(&pcm_bytes[600..], 2000).unwrap(), 2);

        let mut wire = BytesMut::with_capacity(64 * 1024);
        let drained = mux.drain_into(&mut wire, 64 * 1024).unwrap();
        assert!(drained > nal.len() + HEADER_LEN);

        // First two frames on the wire must be Audio (strict audio priority).
        let mut opus_dec = Decoder::new(SAMPLE_RATE, Channels::Mono).unwrap();
        let mut decoded_pcm = [0i16; FRAME_SAMPLES_10MS];

        let (h1, p1) = decode_frame(&mut wire).unwrap().unwrap();
        match Packet::parse(&h1, &p1).unwrap() {
            Packet::Audio(a) => {
                assert_eq!(a.duration, FrameDuration::Ms10);
                assert_eq!(
                    opus_dec.decode(a.opus, &mut decoded_pcm, false).unwrap(),
                    FRAME_SAMPLES_10MS
                );
            }
            other => panic!("expected audio first, got {other:?}"),
        }

        let (h2, p2) = decode_frame(&mut wire).unwrap().unwrap();
        assert_eq!(h2.packet_type(), PacketType::Audio);
        assert_eq!(h2.timestamp_us(), 12_000);
        assert!(matches!(Packet::parse(&h2, &p2).unwrap(), Packet::Audio(_)));

        // Third frame must be the Video keyframe.
        let (h3, p3) = decode_frame(&mut wire).unwrap().unwrap();
        assert_eq!(h3.timestamp_us(), 1000);
        match Packet::parse(&h3, &p3).unwrap() {
            Packet::Video(v) => {
                assert_eq!(v.kind, VideoFrameKind::Keyframe);
                assert_eq!(v.data, &nal);
            }
            other => panic!("expected video third, got {other:?}"),
        }
        assert!(wire.is_empty());
    }

    #[test]
    fn stream_mode_isolation_enforces_camera_and_mic_gates() {
        let state = Arc::new(SenderState::new());
        let (mut video, mut audio, mut mux) = create_media_pipelines(Arc::clone(&state)).unwrap();

        let nal = [0, 0, 0, 1, 0x67, 0x42];
        let pcm = [0i16; FRAME_SAMPLES_10MS];

        // Idle: reject both.
        assert!(!video.push_nal(VideoFrameKind::Config, 1, &nal).unwrap());
        assert_eq!(audio.push_pcm_i16(&pcm, 1).unwrap(), 0);
        assert!(!mux.has_pending());

        // MicOnly: reject video, allow audio.
        state.set_stream_mode(StreamMode::MicOnly);
        assert!(!video.push_nal(VideoFrameKind::Config, 2, &nal).unwrap());
        assert_eq!(audio.push_pcm_i16(&pcm, 2).unwrap(), 1);
        mux.clear();

        // WebcamOnly: allow video, reject audio.
        state.set_stream_mode(StreamMode::WebcamOnly);
        assert!(video.push_nal(VideoFrameKind::Config, 3, &nal).unwrap());
        assert_eq!(audio.push_pcm_i16(&pcm, 3).unwrap(), 0);
        assert!(mux.has_pending());
    }

    #[test]
    fn ring_wraparound_preserves_framed_packets() {
        let state = Arc::new(SenderState::new());
        state.set_stream_mode(StreamMode::WebcamOnly);
        let (mut video, _audio, mut mux) = create_media_pipelines(Arc::clone(&state)).unwrap();

        let payload = vec![0xABu8; 300_000];
        let mut wire = BytesMut::with_capacity(512 * 1024);

        // Push and drain across multiple full ring capacities (~30 * 300KB > 8MB) to force ring wrap.
        for i in 0..32u32 {
            assert!(video.push_nal(VideoFrameKind::PFrame, i, &payload).unwrap());
            wire.clear();
            mux.drain_into(&mut wire, 512 * 1024).unwrap();
            let (h, p) = decode_frame(&mut wire).unwrap().unwrap();
            assert_eq!(h.timestamp_us(), i);
            match Packet::parse(&h, &p).unwrap() {
                Packet::Video(v) => assert_eq!(v.data.len(), payload.len()),
                other => panic!("unexpected packet: {other:?}"),
            }
        }
    }
}
