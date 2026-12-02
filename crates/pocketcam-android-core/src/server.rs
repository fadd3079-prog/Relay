use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use bytes::BytesMut;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use pocketcam_proto::{Command, Packet, StreamMode, decode_frame, encode_ping};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::mux::{ABSTRACT_SOCKET_NAME, MuxConsumer, SenderState};

pub const MDNS_SERVICE_TYPE: &str = "_pocketcam._tcp.local.";

const READ_BUF_CAPACITY: usize = 64 * 1024;
const WRITE_BUF_CAPACITY: usize = 1024 * 1024;
const MAX_DRAIN_BURST_BYTES: usize = 256 * 1024;

/// Host-agnostic callback sink for connection state changes and incoming Desktop commands.
pub trait EventSink: Send + Sync + 'static {
    fn on_connection_changed(&self, connected: bool, is_usb: bool);
    fn on_command(&self, cmd: Command);
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub device_name: String,
    pub tcp_port: u16,
    pub enable_mdns: bool,
    pub enable_abstract_unix: bool,
}

enum AcceptedStream {
    Tcp(TcpStream),
    #[cfg(target_os = "android")]
    Unix(tokio::net::UnixStream),
}

impl AcceptedStream {
    fn is_usb(&self) -> bool {
        match self {
            Self::Tcp(_) => false,
            #[cfg(target_os = "android")]
            Self::Unix(_) => true,
        }
    }
}

enum SessionOutcome {
    Shutdown,
    Disconnected,
    Preempted(AcceptedStream),
}

pub struct DualListeners {
    tcp: TcpListener,
    pub local_tcp_port: u16,
    #[cfg(target_os = "android")]
    unix: Option<tokio::net::UnixListener>,
}

pub async fn bind_listeners(cfg: &ServerConfig) -> Result<DualListeners, std::io::Error> {
    let tcp_addr = SocketAddr::from(([0, 0, 0, 0], cfg.tcp_port));
    let tcp = TcpListener::bind(tcp_addr).await?;
    let local_tcp_port = tcp.local_addr()?.port();

    #[cfg(target_os = "android")]
    let unix = if cfg.enable_abstract_unix {
        match bind_abstract_unix_listener(ABSTRACT_SOCKET_NAME) {
            Ok(u) => Some(u),
            Err(err) => {
                log::warn!("abstract unix socket bind failed: {err}");
                None
            }
        }
    } else {
        None
    };

    #[cfg(not(target_os = "android"))]
    let _ = cfg.enable_abstract_unix;

    Ok(DualListeners {
        tcp,
        local_tcp_port,
        #[cfg(target_os = "android")]
        unix,
    })
}

#[cfg(target_os = "android")]
fn bind_abstract_unix_listener(name: &str) -> Result<tokio::net::UnixListener, std::io::Error> {
    use std::os::android::net::SocketAddrExt;
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
    let std_listener = std::os::unix::net::UnixListener::bind_addr(&addr)?;
    std_listener.set_nonblocking(true)?;
    tokio::net::UnixListener::from_std(std_listener)
}

/// Starts the mDNS advertiser, dual transport listeners, and active client session loop.
pub async fn run_server(
    cfg: ServerConfig,
    listeners: DualListeners,
    state: Arc<SenderState>,
    mut mux: MuxConsumer,
    events: Arc<dyn EventSink>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mdns = if cfg.enable_mdns {
        start_mdns(&cfg.device_name, listeners.local_tcp_port)
    } else {
        None
    };

    let mut pending_next: Option<AcceptedStream> = None;

    while !*shutdown.borrow() {
        let accepted = match pending_next.take() {
            Some(stream) => stream,
            None => {
                match accept_next(&listeners, &mut shutdown).await {
                    Ok(Some(stream)) => stream,
                    Ok(None) => break, // shutdown
                    Err(err) => {
                        log::warn!("accept failed: {err}");
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                        continue;
                    }
                }
            }
        };

        let is_usb = accepted.is_usb();
        mux.clear();
        state.mark_telemetry_dirty();
        events.on_connection_changed(true, is_usb);

        let outcome = match accepted {
            AcceptedStream::Tcp(stream) => {
                let _ = stream.set_nodelay(true);
                run_client_session(stream, &listeners, &state, &mut mux, &events, &mut shutdown)
                    .await
            }
            #[cfg(target_os = "android")]
            AcceptedStream::Unix(stream) => {
                run_client_session(stream, &listeners, &state, &mut mux, &events, &mut shutdown)
                    .await
            }
        };

        match outcome {
            SessionOutcome::Shutdown => {
                state.set_stream_mode(StreamMode::Idle);
                events.on_command(Command::SetStreamMode(StreamMode::Idle));
                events.on_connection_changed(false, is_usb);
                mux.clear();
                break;
            }
            SessionOutcome::Disconnected => {
                state.set_stream_mode(StreamMode::Idle);
                events.on_command(Command::SetStreamMode(StreamMode::Idle));
                events.on_connection_changed(false, is_usb);
                mux.clear();
            }
            SessionOutcome::Preempted(replacement) => {
                // Keep camera/mic mode intact across immediate handoff to replacement socket.
                pending_next = Some(replacement);
            }
        }
    }

    if let Some(daemon) = mdns {
        let _ = daemon.shutdown();
    }
}

async fn accept_next(
    listeners: &DualListeners,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Option<AcceptedStream>, std::io::Error> {
    #[cfg(target_os = "android")]
    {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return Ok(None);
                }
                Ok(None)
            }
            res = listeners.tcp.accept() => {
                let (stream, _) = res?;
                Ok(Some(AcceptedStream::Tcp(stream)))
            }
            res = accept_unix_opt(listeners.unix.as_ref()) => {
                let stream = res?;
                Ok(Some(AcceptedStream::Unix(stream)))
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    {
        tokio::select! {
            _ = shutdown.changed() => {
                let _ = *shutdown.borrow();
                Ok(None)
            }
            res = listeners.tcp.accept() => {
                let (stream, _) = res?;
                Ok(Some(AcceptedStream::Tcp(stream)))
            }
        }
    }
}

#[cfg(target_os = "android")]
async fn accept_unix_opt(
    unix: Option<&tokio::net::UnixListener>,
) -> Result<tokio::net::UnixStream, std::io::Error> {
    match unix {
        Some(listener) => {
            let (stream, _) = listener.accept().await?;
            Ok(stream)
        }
        None => std::future::pending().await,
    }
}

async fn run_client_session<S>(
    mut stream: S,
    listeners: &DualListeners,
    state: &Arc<SenderState>,
    mux: &mut MuxConsumer,
    events: &Arc<dyn EventSink>,
    shutdown: &mut watch::Receiver<bool>,
) -> SessionOutcome
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let start = Instant::now();
    let mut read_buf = BytesMut::with_capacity(READ_BUF_CAPACITY);
    let mut write_buf = BytesMut::with_capacity(WRITE_BUF_CAPACITY);
    let mut read_chunk = [0u8; 16 * 1024];

    // Send initial telemetry packet immediately upon connection.
    if flush_outbound(&mut stream, state, mux, &mut write_buf, start)
        .await
        .is_err()
    {
        return SessionOutcome::Disconnected;
    }

    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return SessionOutcome::Shutdown;
                }
            }
            acc = accept_replacement(listeners) => {
                if let Ok(next) = acc {
                    return SessionOutcome::Preempted(next);
                }
            }
            read_res = stream.read(&mut read_chunk) => {
                let n = match read_res {
                    Ok(0) | Err(_) => return SessionOutcome::Disconnected,
                    Ok(n) => n,
                };
                read_buf.extend_from_slice(&read_chunk[..n]);

                loop {
                    match decode_frame(&mut read_buf) {
                        Ok(Some((header, payload))) => {
                            let Ok(pkt) = Packet::parse(&header, &payload) else {
                                return SessionOutcome::Disconnected;
                            };
                            match pkt {
                                Packet::Command(cmd) => {
                                    if let Command::SetStreamMode(mode) = cmd {
                                        state.set_stream_mode(mode);
                                        if mode == StreamMode::Idle {
                                            mux.clear();
                                        }
                                    }
                                    events.on_command(cmd);
                                }
                                Packet::Ping(data) => {
                                    let mut reply = [0u8; 64];
                                    let len = data.len().min(reply.len());
                                    reply[..len].copy_from_slice(&data[..len]);
                                    if len >= 1 && reply[0] == b'P' {
                                        reply[0] = b'R';
                                    }
                                    write_buf.clear();
                                    let ts_us = start.elapsed().as_micros() as u32;
                                    if encode_ping(ts_us, &reply[..len], &mut write_buf).is_ok()
                                        && stream.write_all(&write_buf).await.is_err()
                                    {
                                        return SessionOutcome::Disconnected;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Ok(None) => break,
                        Err(_) => return SessionOutcome::Disconnected,
                    }
                }
            }
            _ = state.notify.notified() => {
                if flush_outbound(&mut stream, state, mux, &mut write_buf, start).await.is_err() {
                    return SessionOutcome::Disconnected;
                }
                if mux.has_pending() {
                    state.notify.notify_one();
                }
            }
        }
    }
}

async fn accept_replacement(listeners: &DualListeners) -> Result<AcceptedStream, std::io::Error> {
    #[cfg(target_os = "android")]
    {
        tokio::select! {
            res = listeners.tcp.accept() => {
                let (stream, _) = res?;
                Ok(AcceptedStream::Tcp(stream))
            }
            res = accept_unix_opt(listeners.unix.as_ref()) => {
                let stream = res?;
                Ok(AcceptedStream::Unix(stream))
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let (stream, _) = listeners.tcp.accept().await?;
        Ok(AcceptedStream::Tcp(stream))
    }
}

async fn flush_outbound<S>(
    stream: &mut S,
    state: &SenderState,
    mux: &mut MuxConsumer,
    write_buf: &mut BytesMut,
    start: Instant,
) -> Result<(), std::io::Error>
where
    S: AsyncWrite + Unpin,
{
    write_buf.clear();
    if let Some(telemetry) = state.take_telemetry_if_dirty() {
        let ts_us = start.elapsed().as_micros() as u32;
        let _ = telemetry.encode(ts_us, write_buf);
    }
    if mux.drain_into(write_buf, MAX_DRAIN_BURST_BYTES).is_err() {
        return Err(std::io::Error::other("mux drain failed"));
    }
    if !write_buf.is_empty() {
        stream.write_all(write_buf).await?;
    }
    Ok(())
}

fn start_mdns(device_name: &str, port: u16) -> Option<ServiceDaemon> {
    let daemon = match ServiceDaemon::new() {
        Ok(d) => d,
        Err(err) => {
            log::warn!("failed to start mDNS daemon: {err}");
            return None;
        }
    };

    let clean_name: String = device_name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect();
    let instance = if clean_name.is_empty() {
        "Relay".to_owned()
    } else {
        clean_name
    };

    let host_slug: String = instance
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed_host = host_slug.trim_matches('-');
    let host_label = if trimmed_host.is_empty() {
        "pocketcam"
    } else {
        trimmed_host
    };
    let host = format!("{host_label}.local.");

    let info = match ServiceInfo::new(
        MDNS_SERVICE_TYPE,
        &instance,
        &host,
        (),
        port,
        &[("ver", "1")][..],
    ) {
        Ok(i) => i.enable_addr_auto(),
        Err(err) => {
            log::warn!("failed to construct mDNS ServiceInfo: {err}");
            let _ = daemon.shutdown();
            return None;
        }
    };

    if let Err(err) = daemon.register(info) {
        log::warn!("failed to register mDNS service: {err}");
        let _ = daemon.shutdown();
        return None;
    }

    let _ = ABSTRACT_SOCKET_NAME;
    Some(daemon)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::create_media_pipelines;
    use pocketcam_proto::{CameraLens, FocusMode, Telemetry, VideoFrameKind};
    use std::sync::Mutex;

    struct TestSink {
        events: Mutex<Vec<String>>,
        commands: Mutex<Vec<Command>>,
    }

    impl TestSink {
        fn new() -> Self {
            Self {
                events: Mutex::new(Vec::new()),
                commands: Mutex::new(Vec::new()),
            }
        }
    }

    impl EventSink for TestSink {
        fn on_connection_changed(&self, connected: bool, is_usb: bool) {
            self.events
                .lock()
                .unwrap()
                .push(format!("conn:{connected}:{is_usb}"));
        }

        fn on_command(&self, cmd: Command) {
            self.commands.lock().unwrap().push(cmd);
        }
    }

    #[tokio::test]
    async fn tcp_server_sends_telemetry_echoes_ping_and_streams_media() {
        let state = Arc::new(SenderState::new());
        state.update_telemetry(Telemetry {
            min_ev: -8,
            max_ev: 8,
            max_zoom_x100: 400,
            active_lens: CameraLens::BackMain,
            battery_pct: 85,
            temp_celsius: 32,
        });

        let (mut video, _audio, mux) = create_media_pipelines(Arc::clone(&state)).unwrap();
        let sink = Arc::new(TestSink::new());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let cfg = ServerConfig {
            device_name: "TestPhone".into(),
            tcp_port: 0,
            enable_mdns: false,
            enable_abstract_unix: false,
        };
        let listeners = bind_listeners(&cfg).await.unwrap();
        let port = listeners.local_tcp_port;

        let srv_state = Arc::clone(&state);
        let srv_sink = Arc::clone(&sink) as Arc<dyn EventSink>;
        let server_task = tokio::spawn(async move {
            run_server(cfg, listeners, srv_state, mux, srv_sink, shutdown_rx).await;
        });

        let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut rbuf = BytesMut::with_capacity(8192);
        let mut tmp = [0u8; 4096];

        // Expect initial Telemetry packet automatically.
        let n = client.read(&mut tmp).await.unwrap();
        rbuf.extend_from_slice(&tmp[..n]);
        let (h, p) = decode_frame(&mut rbuf).unwrap().unwrap();
        match Packet::parse(&h, &p).unwrap() {
            Packet::Telemetry(t) => assert_eq!(t.battery_pct, 85),
            other => panic!("expected telemetry, got {other:?}"),
        }

        // Send SetStreamMode(Hybrid) + SetFocus + Ping.
        let mut wbuf = BytesMut::with_capacity(256);
        Command::SetStreamMode(StreamMode::Hybrid)
            .encode(10, &mut wbuf)
            .unwrap();
        Command::SetFocus {
            mode: FocusMode::TouchTrigger,
            norm_x: 5000,
            norm_y: 2500,
        }
        .encode(20, &mut wbuf)
        .unwrap();
        encode_ping(30, b"P12345678", &mut wbuf).unwrap();
        client.write_all(&wbuf).await.unwrap();

        // Read Ping echo ('P' flipped to 'R').
        let mut got_pong = false;
        for _ in 0..10 {
            if let Some((ph, pp)) = decode_frame(&mut rbuf).unwrap()
                && let Packet::Ping(d) = Packet::parse(&ph, &pp).unwrap()
            {
                assert_eq!(d, b"R12345678");
                got_pong = true;
                break;
            }
            let n = client.read(&mut tmp).await.unwrap();
            rbuf.extend_from_slice(&tmp[..n]);
        }
        assert!(got_pong);

        // Push a video frame and verify it arrives on the client.
        assert!(
            video
                .push_nal(VideoFrameKind::Keyframe, 777, &[0, 0, 0, 1, 0x65])
                .unwrap()
        );
        let mut got_video = false;
        for _ in 0..10 {
            if let Some((vh, vp)) = decode_frame(&mut rbuf).unwrap()
                && let Packet::Video(v) = Packet::parse(&vh, &vp).unwrap()
            {
                assert_eq!(v.kind, VideoFrameKind::Keyframe);
                assert_eq!(v.data, &[0, 0, 0, 1, 0x65]);
                got_video = true;
                break;
            }
            let n = client.read(&mut tmp).await.unwrap();
            rbuf.extend_from_slice(&tmp[..n]);
        }
        assert!(got_video);

        {
            let cmds = sink.commands.lock().unwrap();
            assert_eq!(cmds.len(), 2);
            assert_eq!(cmds[0], Command::SetStreamMode(StreamMode::Hybrid));
        }

        let _ = shutdown_tx.send(true);
        let _ = server_task.await;
    }
}
