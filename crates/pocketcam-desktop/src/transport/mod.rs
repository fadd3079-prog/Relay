pub mod adb;
pub mod mdns;
pub mod session;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui;
use pocketcam_proto::{Command, StreamMode, Telemetry};

use crate::audio::AudioControls;
use crate::video::{DecoderBackend, VideoFrame};

pub use mdns::MdnsDevice;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportKind {
    UsbAdb,
    Wifi,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting(String),
    Connected { kind: TransportKind, peer: String },
}

/// Actions sent from the UI thread to the background Tokio transport supervisor.
#[derive(Debug, Clone)]
pub enum TransportAction {
    ConnectWifi { addr: SocketAddr, label: String },
    Disconnect,
    SetAutoAdb(bool),
    SendCommand(Command),
    SetMirror(bool),
    SetAudioOutputDevice(Option<String>),
}

/// UI-observable transport and telemetry snapshot.
#[derive(Debug, Clone)]
pub struct TransportStatus {
    pub connection: ConnectionState,
    pub latency_ms: Option<f32>,
    pub fps: u32,
    pub telemetry: Option<Telemetry>,
    pub decoder_backend: Option<DecoderBackend>,
    pub active_audio_device: Option<String>,
    pub last_error: Option<String>,
}

impl Default for TransportStatus {
    fn default() -> Self {
        Self {
            connection: ConnectionState::Disconnected,
            latency_ms: None,
            fps: 0,
            telemetry: None,
            decoder_backend: None,
            active_audio_device: None,
            last_error: None,
        }
    }
}

/// Thread-safe state shared between the async pipeline and the `eframe` UI thread.
pub struct SharedAppState {
    pub audio_controls: Arc<AudioControls>,
    pub mirror: AtomicBool,
    stream_mode: AtomicU8,
    status: Mutex<TransportStatus>,
    audio_device_pref: Mutex<Option<String>>,
    pub mdns_devices: Arc<Mutex<Vec<MdnsDevice>>>,
    preview_frame: Mutex<VideoFrame>,
    preview_generation: AtomicU64,
    egui_ctx: Mutex<Option<egui::Context>>,
}

impl Default for SharedAppState {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedAppState {
    pub fn new() -> Self {
        Self {
            audio_controls: Arc::new(AudioControls::new()),
            mirror: AtomicBool::new(false),
            stream_mode: AtomicU8::new(u8::from(StreamMode::Hybrid)),
            status: Mutex::new(TransportStatus::default()),
            audio_device_pref: Mutex::new(None),
            mdns_devices: Arc::new(Mutex::new(Vec::new())),
            preview_frame: Mutex::new(VideoFrame::with_capacity_1080p()),
            preview_generation: AtomicU64::new(0),
            egui_ctx: Mutex::new(None),
        }
    }

    pub fn register_egui_ctx(&self, ctx: egui::Context) {
        if let Ok(mut guard) = self.egui_ctx.lock() {
            *guard = Some(ctx);
        }
    }

    pub fn stream_mode(&self) -> StreamMode {
        StreamMode::try_from(self.stream_mode.load(Ordering::Relaxed)).unwrap_or(StreamMode::Hybrid)
    }

    pub fn set_stream_mode(&self, mode: StreamMode) {
        self.stream_mode.store(u8::from(mode), Ordering::Relaxed);
    }

    pub fn audio_device_pref(&self) -> Option<String> {
        self.audio_device_pref.lock().ok().and_then(|g| g.clone())
    }

    pub fn set_audio_device_pref(&self, pref: Option<String>) {
        if let Ok(mut g) = self.audio_device_pref.lock() {
            *g = pref;
        }
    }

    pub fn status_snapshot(&self) -> TransportStatus {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn mdns_snapshot(&self) -> Vec<MdnsDevice> {
        self.mdns_devices
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn preview_generation(&self) -> u64 {
        self.preview_generation.load(Ordering::Acquire)
    }

    /// Copies the latest decoded RGBA frame into caller-owned pre-allocated storage if newer than `last_gen`.
    pub fn take_preview_if_newer(
        &self,
        last_gen: u64,
        out_rgba: &mut Vec<u8>,
    ) -> Option<(u64, u32, u32)> {
        let cur = self.preview_generation.load(Ordering::Acquire);
        if cur == last_gen || cur == 0 {
            return None;
        }
        let guard = self.preview_frame.lock().ok()?;
        if guard.width == 0 || guard.height == 0 || guard.rgba.is_empty() {
            return None;
        }
        out_rgba.resize(guard.rgba.len(), 0);
        out_rgba.copy_from_slice(&guard.rgba);
        Some((cur, guard.width, guard.height))
    }

    pub fn publish_preview_frame(&self, src: &VideoFrame) {
        if let Ok(mut dst) = self.preview_frame.lock() {
            dst.resize_planes(src.width, src.height);
            dst.rgba.copy_from_slice(&src.rgba);
            dst.timestamp_us = src.timestamp_us;
            let frame_gen = self
                .preview_generation
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1);
            dst.generation = frame_gen;
        }
        if let Ok(guard) = self.egui_ctx.lock()
            && let Some(ctx) = guard.as_ref()
        {
            ctx.request_repaint();
        }
    }

    pub fn clear_preview_frame(&self) {
        if let Ok(mut dst) = self.preview_frame.lock() {
            dst.width = 0;
            dst.height = 0;
        }
        self.preview_generation.store(0, Ordering::Release);
    }

    pub(crate) fn set_connection(&self, conn: ConnectionState) {
        if let Ok(mut s) = self.status.lock() {
            s.connection = conn;
            if matches!(s.connection, ConnectionState::Connected { .. }) {
                s.last_error = None;
            }
        }
        self.request_repaint();
    }

    pub(crate) fn set_latency_ms(&self, ms: Option<f32>) {
        if let Ok(mut s) = self.status.lock() {
            s.latency_ms = ms;
        }
    }

    pub(crate) fn set_fps(&self, fps: u32) {
        if let Ok(mut s) = self.status.lock() {
            s.fps = fps;
        }
    }

    pub(crate) fn set_telemetry(&self, telemetry: Option<Telemetry>) {
        if let Ok(mut s) = self.status.lock() {
            s.telemetry = telemetry;
        }
        self.request_repaint();
    }

    pub(crate) fn set_decoder_backend(&self, backend: Option<DecoderBackend>) {
        if let Ok(mut s) = self.status.lock() {
            s.decoder_backend = backend;
        }
    }

    pub(crate) fn set_active_audio_device(&self, name: Option<String>) {
        if let Ok(mut s) = self.status.lock() {
            s.active_audio_device = name;
        }
    }

    pub(crate) fn set_last_error(&self, err: Option<String>) {
        if let Ok(mut s) = self.status.lock() {
            s.last_error = err;
        }
        self.request_repaint();
    }

    pub(crate) fn clear_session_metrics(&self) {
        if let Ok(mut s) = self.status.lock() {
            s.latency_ms = None;
            s.fps = 0;
            s.telemetry = None;
            s.decoder_backend = None;
            s.active_audio_device = None;
        }
        self.clear_preview_frame();
        self.request_repaint();
    }

    fn request_repaint(&self) {
        if let Ok(guard) = self.egui_ctx.lock()
            && let Some(ctx) = guard.as_ref()
        {
            ctx.request_repaint();
        }
    }
}
