use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use pocketcam_proto::{Command, Packet, PacketHeader, StreamMode, decode_frame, encode_ping};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, watch};

use crate::audio::{AudioOutputStream, AudioPipeline};
use crate::video::{H264Decoder, VideoFrame, VirtualCamManager};

use super::adb::{ADB_LOCAL_PORT, AdbEvent};
use super::{ConnectionState, SharedAppState, TransportAction, TransportKind};

const READ_BUF_CAPACITY: usize = 2 * 1024 * 1024;
const WRITE_BUF_CAPACITY: usize = 256;
const PING_INTERVAL: Duration = Duration::from_secs(1);
const FREEZE_TICK_INTERVAL: Duration = Duration::from_millis(33);
const SWITCH_CAM_FREEZE_DURATION: Duration = Duration::from_millis(1200);

/// Supervises USB ADB auto-connect, manual Wi-Fi connections, strict resource isolation
/// (`Idle` / `WebcamOnly` / `MicOnly` / `Hybrid`), and real-time audio/video dispatch.
pub fn spawn_transport_supervisor(
    shared: Arc<SharedAppState>,
    mut action_rx: mpsc::UnboundedReceiver<TransportAction>,
    mut adb_rx: mpsc::UnboundedReceiver<AdbEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut active_target: Option<(SocketAddr, TransportKind, String)> = None;
        let mut user_disconnected = false;
        let mut auto_adb_enabled = true;

        loop {
            while let Ok(act) = action_rx.try_recv() {
                match act {
                    TransportAction::ConnectWifi { addr, label } => {
                        user_disconnected = false;
                        active_target = Some((addr, TransportKind::Wifi, label));
                    }
                    TransportAction::Disconnect => {
                        user_disconnected = true;
                        active_target = None;
                        shared.set_connection(ConnectionState::Disconnected);
                    }
                    TransportAction::SetAutoAdb(enabled) => {
                        auto_adb_enabled = enabled;
                        if enabled {
                            user_disconnected = false;
                        }
                    }
                    TransportAction::SendCommand(_)
                    | TransportAction::SetMirror(_)
                    | TransportAction::SetAudioOutputDevice(_) => {}
                }
            }

            if active_target.is_none() && auto_adb_enabled && !user_disconnected {
                while let Ok(ev) = adb_rx.try_recv() {
                    if let AdbEvent::Forwarded { serial, port } = ev {
                        let addr = SocketAddr::from(([127, 0, 0, 1], port));
                        active_target = Some((addr, TransportKind::UsbAdb, serial));
                    }
                }
            } else {
                while adb_rx.try_recv().is_ok() {}
            }

            if let Some((addr, kind, peer)) = active_target.clone() {
                shared.set_connection(ConnectionState::Connecting(peer.clone()));
                match TcpStream::connect(addr).await {
                    Ok(stream) => {
                        let _ = stream.set_nodelay(true);
                        shared.set_connection(ConnectionState::Connected {
                            kind,
                            peer: peer.clone(),
                        });
                        let switch_target = run_session(
                            stream,
                            kind,
                            Arc::clone(&shared),
                            &mut action_rx,
                            &mut adb_rx,
                            &mut shutdown,
                            &mut auto_adb_enabled,
                        )
                        .await;

                        shared.clear_session_metrics();
                        match switch_target {
                            SessionExit::Shutdown => break,
                            SessionExit::UserDisconnected => {
                                user_disconnected = true;
                                active_target = None;
                                shared.set_connection(ConnectionState::Disconnected);
                            }
                            SessionExit::SwitchToWifi { addr, label } => {
                                user_disconnected = false;
                                active_target = Some((addr, TransportKind::Wifi, label));
                            }
                            SessionExit::PeerLost(err) => {
                                log::warn!("session ended ({err})");
                                if kind == TransportKind::Wifi {
                                    // Avoid spinning in tight reconnect loop on dead Wi-Fi IP; wait for user or ADB.
                                    active_target = None;
                                }
                                shared.set_connection(ConnectionState::Disconnected);
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                        }
                    }
                    Err(err) => {
                        log::debug!("connect {addr} failed: {err}");
                        if kind == TransportKind::Wifi {
                            shared.set_last_error(Some(format!("Wi-Fi connect failed: {err}")));
                            active_target = None;
                        }
                        shared.set_connection(ConnectionState::Disconnected);
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
            } else {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                    Some(act) = action_rx.recv() => {
                        match act {
                            TransportAction::ConnectWifi { addr, label } => {
                                user_disconnected = false;
                                active_target = Some((addr, TransportKind::Wifi, label));
                            }
                            TransportAction::Disconnect => {
                                user_disconnected = true;
                                active_target = None;
                            }
                            TransportAction::SetAutoAdb(enabled) => {
                                auto_adb_enabled = enabled;
                                if enabled {
                                    user_disconnected = false;
                                }
                            }
                            TransportAction::SetMirror(m) => {
                                shared.mirror.store(m, Ordering::Relaxed);
                            }
                            TransportAction::SetAudioOutputDevice(dev) => {
                                shared.set_audio_device_pref(dev);
                            }
                            TransportAction::SendCommand(Command::SetStreamMode(mode)) => {
                                shared.set_stream_mode(mode);
                            }
                            TransportAction::SendCommand(_) => {}
                        }
                    }
                    Some(ev) = adb_rx.recv() => {
                        if auto_adb_enabled
                            && !user_disconnected
                            && let AdbEvent::Forwarded { serial, port } = ev
                        {
                            let addr = SocketAddr::from(([127, 0, 0, 1], port));
                            active_target = Some((addr, TransportKind::UsbAdb, serial));
                        }
                    }
                }
            }

            if *shutdown.borrow() {
                break;
            }
        }
    })
}

enum SessionExit {
    Shutdown,
    UserDisconnected,
    SwitchToWifi { addr: SocketAddr, label: String },
    PeerLost(String),
}

struct SessionResources {
    video_decoder: Option<H264Decoder>,
    vcam: Option<VirtualCamManager>,
    audio_pipeline: Option<AudioPipeline>,
    audio_out: Option<AudioOutputStream>,
    decode_frame: VideoFrame,
    fps_counter: u32,
    fps_window_start: Instant,
    target_fps: u32,
}

impl SessionResources {
    fn new() -> Self {
        Self {
            video_decoder: None,
            vcam: None,
            audio_pipeline: None,
            audio_out: None,
            decode_frame: VideoFrame::with_capacity_1080p(),
            fps_counter: 0,
            fps_window_start: Instant::now(),
            target_fps: 30,
        }
    }

    /// Enforces PRD §1 rule 3: strict isolation for `Idle`, `WebcamOnly`, `MicOnly`, `Hybrid`.
    fn apply_stream_mode(&mut self, mode: StreamMode, shared: &SharedAppState) {
        if mode.uses_camera() {
            if self.video_decoder.is_none() {
                match H264Decoder::new() {
                    Ok(dec) => {
                        shared.set_decoder_backend(Some(dec.backend()));
                        self.video_decoder = Some(dec);
                    }
                    Err(err) => {
                        shared.set_last_error(Some(format!("Video decoder init failed: {err}")));
                    }
                }
            }
            if self.vcam.is_none() {
                let mut mgr = VirtualCamManager::new();
                mgr.set_fps(self.target_fps);
                self.vcam = Some(mgr);
            }
        } else {
            self.video_decoder = None;
            if let Some(mut vcam) = self.vcam.take() {
                vcam.stop();
            }
            shared.set_decoder_backend(None);
            shared.clear_preview_frame();
        }

        if mode.uses_mic() {
            if self.audio_pipeline.is_none() {
                match AudioPipeline::new(Arc::clone(&shared.audio_controls)) {
                    Ok((pipeline, consumer)) => {
                        self.audio_pipeline = Some(pipeline);
                        let pref = shared.audio_device_pref();
                        match AudioOutputStream::start(pref.as_deref(), consumer) {
                            Ok(out) => {
                                shared.set_active_audio_device(Some(out.device_name().to_owned()));
                                self.audio_out = Some(out);
                            }
                            Err(err) => {
                                shared.set_last_error(Some(format!("Audio output failed: {err}")));
                            }
                        }
                    }
                    Err(err) => {
                        shared.set_last_error(Some(format!("Audio pipeline init failed: {err}")));
                    }
                }
            }
        } else {
            self.audio_out = None;
            self.audio_pipeline = None;
            shared.set_active_audio_device(None);
            shared.audio_controls.store_peak_vu(0.0);
        }
    }

    fn rebuild_audio_output(&mut self, shared: &SharedAppState) {
        if self.audio_pipeline.is_none() {
            return;
        }
        self.audio_out = None;
        self.audio_pipeline = None;
        if let Ok((pipeline, consumer)) = AudioPipeline::new(Arc::clone(&shared.audio_controls)) {
            self.audio_pipeline = Some(pipeline);
            let pref = shared.audio_device_pref();
            match AudioOutputStream::start(pref.as_deref(), consumer) {
                Ok(out) => {
                    shared.set_active_audio_device(Some(out.device_name().to_owned()));
                    self.audio_out = Some(out);
                }
                Err(err) => {
                    shared.set_last_error(Some(format!("Audio switch failed: {err}")));
                }
            }
        }
    }
}

async fn run_session(
    mut stream: TcpStream,
    kind: TransportKind,
    shared: Arc<SharedAppState>,
    action_rx: &mut mpsc::UnboundedReceiver<TransportAction>,
    adb_rx: &mut mpsc::UnboundedReceiver<AdbEvent>,
    shutdown: &mut watch::Receiver<bool>,
    auto_adb_enabled: &mut bool,
) -> SessionExit {
    let start = Instant::now();
    let mut read_buf = BytesMut::with_capacity(READ_BUF_CAPACITY);
    let mut write_buf = BytesMut::with_capacity(WRITE_BUF_CAPACITY);
    let mut chunk = [0u8; 64 * 1024];

    let mut res = SessionResources::new();
    let initial_mode = shared.stream_mode();
    res.apply_stream_mode(initial_mode, &shared);

    // Push initial stream mode immediately upon connecting so sender starts in sync.
    if initial_mode != StreamMode::Idle {
        let ts = start.elapsed().as_micros() as u32;
        if Command::SetStreamMode(initial_mode)
            .encode(ts, &mut write_buf)
            .is_ok()
            && let Err(err) = stream.write_all(&write_buf).await
        {
            return SessionExit::PeerLost(err.to_string());
        }
        write_buf.clear();
    }

    let mut ping_timer = tokio::time::interval(PING_INTERVAL);
    let mut freeze_timer = tokio::time::interval(FREEZE_TICK_INTERVAL);

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return SessionExit::Shutdown;
                }
            }
            _ = ping_timer.tick() => {
                let ts_us = start.elapsed().as_micros() as u32;
                let mut payload = [0u8; 9];
                payload[0] = b'P';
                payload[1..9].copy_from_slice(&(start.elapsed().as_micros() as u64).to_be_bytes());
                write_buf.clear();
                if encode_ping(ts_us, &payload, &mut write_buf).is_ok()
                    && let Err(err) = stream.write_all(&write_buf).await
                {
                    return SessionExit::PeerLost(err.to_string());
                }
            }
            _ = freeze_timer.tick() => {
                if let Some(vcam) = res.vcam.as_mut()
                    && vcam.is_freezing()
                {
                    let _ = vcam.tick_freeze();
                }
            }
            Some(act) = action_rx.recv() => {
                match act {
                    TransportAction::Disconnect => return SessionExit::UserDisconnected,
                    TransportAction::ConnectWifi { addr, label } => {
                        return SessionExit::SwitchToWifi { addr, label };
                    }
                    TransportAction::SetAutoAdb(enabled) => *auto_adb_enabled = enabled,
                    TransportAction::SetMirror(m) => shared.mirror.store(m, Ordering::Relaxed),
                    TransportAction::SetAudioOutputDevice(dev) => {
                        shared.set_audio_device_pref(dev);
                        res.rebuild_audio_output(&shared);
                    }
                    TransportAction::SendCommand(cmd) => {
                        match cmd {
                            Command::SetStreamMode(mode) => {
                                shared.set_stream_mode(mode);
                                res.apply_stream_mode(mode, &shared);
                            }
                            Command::SwitchCamera(_) => {
                                if let Some(vcam) = res.vcam.as_mut() {
                                    vcam.begin_freeze(SWITCH_CAM_FREEZE_DURATION);
                                }
                                if let Some(dec) = res.video_decoder.as_mut() {
                                    let _ = dec.reset();
                                }
                            }
                            Command::SetVideoConfig { fps, .. } => {
                                res.target_fps = u32::from(fps).max(1);
                                if let Some(vcam) = res.vcam.as_mut() {
                                    vcam.set_fps(res.target_fps);
                                }
                            }
                            _ => {}
                        }
                        let ts_us = start.elapsed().as_micros() as u32;
                        write_buf.clear();
                        if cmd.encode(ts_us, &mut write_buf).is_ok()
                            && let Err(err) = stream.write_all(&write_buf).await
                        {
                            return SessionExit::PeerLost(err.to_string());
                        }
                    }
                }
            }
            Some(ev) = adb_rx.recv() => {
                if kind == TransportKind::UsbAdb
                    && matches!(ev, AdbEvent::NoDevice)
                    && !*auto_adb_enabled
                {
                    // Ignore if user disabled ADB auto.
                } else {
                    let _ = (ADB_LOCAL_PORT, ev);
                }
            }
            read_res = stream.read(&mut chunk) => {
                let n = match read_res {
                    Ok(0) => return SessionExit::PeerLost("peer closed connection".into()),
                    Ok(n) => n,
                    Err(err) => return SessionExit::PeerLost(err.to_string()),
                };
                read_buf.extend_from_slice(&chunk[..n]);

                loop {
                    match decode_frame(&mut read_buf) {
                        Ok(Some((header, payload))) => {
                            if let Err(err) = handle_packet(
                                &header,
                                &payload,
                                &start,
                                &shared,
                                &mut res,
                                &mut stream,
                                &mut write_buf,
                            ).await {
                                return SessionExit::PeerLost(err);
                            }
                        }
                        Ok(None) => break,
                        Err(err) => return SessionExit::PeerLost(format!("protocol error: {err}")),
                    }
                }
            }
        }
    }
}

async fn handle_packet(
    header: &PacketHeader,
    payload: &[u8],
    start: &Instant,
    shared: &SharedAppState,
    res: &mut SessionResources,
    stream: &mut TcpStream,
    write_buf: &mut BytesMut,
) -> Result<(), String> {
    let pkt = Packet::parse(header, payload).map_err(|e| e.to_string())?;
    let mode = shared.stream_mode();

    match pkt {
        Packet::Video(v) => {
            if !mode.uses_camera() {
                return Ok(());
            }
            let Some(dec) = res.video_decoder.as_mut() else {
                return Ok(());
            };
            match dec.decode_packet(v.kind, v.data, header.timestamp_us(), &mut res.decode_frame) {
                Ok(true) => {
                    shared.set_decoder_backend(Some(dec.backend()));
                    let mirror = shared.mirror.load(Ordering::Relaxed);
                    if let Some(vcam) = res.vcam.as_mut()
                        && let Err(err) = vcam.push_frame(
                            &res.decode_frame.nv12,
                            res.decode_frame.width,
                            res.decode_frame.height,
                            mirror,
                        )
                    {
                        shared.set_last_error(Some(err.to_string()));
                    }
                    shared.publish_preview_frame(&res.decode_frame);

                    res.fps_counter += 1;
                    let elapsed = res.fps_window_start.elapsed();
                    if elapsed >= Duration::from_secs(1) {
                        let fps = (res.fps_counter as f32 / elapsed.as_secs_f32()).round() as u32;
                        shared.set_fps(fps);
                        res.fps_counter = 0;
                        res.fps_window_start = Instant::now();
                    }
                }
                Ok(false) => {}
                Err(err) => {
                    log::warn!("video decode error: {err}");
                }
            }
        }
        Packet::Audio(a) => {
            if !mode.uses_mic() {
                return Ok(());
            }
            if let Some(pipeline) = res.audio_pipeline.as_mut()
                && let Err(err) = pipeline.push_opus_packet(a.duration, a.opus)
            {
                log::warn!("audio decode error: {err}");
            }
        }
        Packet::Telemetry(t) => {
            shared.set_telemetry(Some(t));
        }
        Packet::Ping(data) => {
            if data.len() == 9 && data[0] == b'R' {
                let sent_us = u64::from_be_bytes([
                    data[1], data[2], data[3], data[4], data[5], data[6], data[7], data[8],
                ]);
                let now_us = start.elapsed().as_micros() as u64;
                let rtt_ms = (now_us.saturating_sub(sent_us) as f32) / 1000.0;
                shared.set_latency_ms(Some(rtt_ms));
            } else {
                // Echo back ping with 'R' reply marker when tagged 'P', or verbatim otherwise.
                let mut reply = [0u8; 64];
                let len = data.len().min(reply.len());
                reply[..len].copy_from_slice(&data[..len]);
                if len >= 1 && reply[0] == b'P' {
                    reply[0] = b'R';
                }
                write_buf.clear();
                let ts = start.elapsed().as_micros() as u32;
                if encode_ping(ts, &reply[..len], write_buf).is_ok() {
                    stream
                        .write_all(write_buf)
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        Packet::Command(_) => {}
    }

    Ok(())
}
