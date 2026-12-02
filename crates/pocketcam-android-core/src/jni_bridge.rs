use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use android_logger::Config as LogConfig;
use jni::errors::LogErrorAndDefault;
use jni::objects::{JByteBuffer, JClass, JObject, JString, JValue};
use jni::refs::Global;
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong};
use jni::{EnvUnowned, JavaVM, jni_sig, jni_str};
use log::LevelFilter;
use pocketcam_proto::{CameraLens, Command, StreamMode, Telemetry, VideoFrameKind};
use tokio::sync::watch;

use crate::mux::{
    AudioProducer, DEFAULT_TCP_PORT, SenderState, VideoProducer, create_media_pipelines,
};
use crate::server::{EventSink, ServerConfig, bind_listeners, run_server};

struct EngineRuntime {
    shutdown_tx: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
}

static ENGINE: Mutex<Option<EngineRuntime>> = Mutex::new(None);
static VIDEO_PRODUCER: Mutex<Option<VideoProducer>> = Mutex::new(None);
static AUDIO_PRODUCER: Mutex<Option<AudioProducer>> = Mutex::new(None);
static STATE_REF: Mutex<Option<Arc<SenderState>>> = Mutex::new(None);

struct JniEventSink {
    jvm: JavaVM,
    callback: Global<JObject<'static>>,
}

impl EventSink for JniEventSink {
    fn on_connection_changed(&self, connected: bool, is_usb: bool) {
        let _ = self
            .jvm
            .attach_current_thread(|env| -> jni::errors::Result<()> {
                env.call_method(
                    self.callback.as_obj(),
                    jni_str!("onConnectionChanged"),
                    jni_sig!("(ZZ)V"),
                    &[
                        JValue::Bool(jboolean::from(connected)),
                        JValue::Bool(jboolean::from(is_usb)),
                    ],
                )?;
                Ok(())
            });
    }

    fn on_command(&self, cmd: Command) {
        let (id, a1, a2, a3, a4): (i32, i32, i32, i32, i32) = match cmd {
            Command::SetStreamMode(m) => (1, i32::from(u8::from(m)), 0, 0, 0),
            Command::SwitchCamera(l) => (2, i32::from(u8::from(l)), 0, 0, 0),
            Command::SetVideoConfig {
                width,
                height,
                fps,
                bitrate_kbps,
            } => (
                3,
                i32::from(width),
                i32::from(height),
                i32::from(fps),
                i32::from(bitrate_kbps),
            ),
            Command::SetExposureMode { is_manual, ev_step } => {
                (4, i32::from(is_manual), i32::from(ev_step), 0, 0)
            }
            Command::SetFocus {
                mode,
                norm_x,
                norm_y,
            } => (
                5,
                i32::from(u8::from(mode)),
                i32::from(norm_x),
                i32::from(norm_y),
                0,
            ),
            Command::SetWhiteBalance { is_manual, kelvin } => {
                (6, i32::from(is_manual), i32::from(kelvin), 0, 0)
            }
            Command::SetZoom { zoom_ratio_x100 } => (7, i32::from(zoom_ratio_x100), 0, 0, 0),
            Command::SetMicSource(s) => (8, i32::from(u8::from(s)), 0, 0, 0),
        };

        let _ = self
            .jvm
            .attach_current_thread(|env| -> jni::errors::Result<()> {
                env.call_method(
                    self.callback.as_obj(),
                    jni_str!("onCommand"),
                    jni_sig!("(IIIII)V"),
                    &[
                        JValue::Int(id),
                        JValue::Int(a1),
                        JValue::Int(a2),
                        JValue::Int(a3),
                        JValue::Int(a4),
                    ],
                )?;
                Ok(())
            });
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_pocketcam_NativeBridge_nativeInit<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    callback: JObject<'caller>,
    device_name: JString<'caller>,
    tcp_port: jint,
) -> jboolean {
    android_logger::init_once(
        LogConfig::default()
            .with_max_level(LevelFilter::Info)
            .with_tag("PocketCamCore"),
    );

    unowned_env
        .with_env(|env| -> jni::errors::Result<jboolean> {
            let mut engine_guard = match ENGINE.lock() {
                Ok(g) => g,
                Err(_) => return Ok(JNI_FALSE),
            };
            if engine_guard.is_some() {
                return Ok(JNI_TRUE);
            }

            let jvm = env.get_java_vm()?;
            let global_cb = env.new_global_ref(&callback)?;
            let name = device_name
                .try_to_string(env)
                .unwrap_or_else(|_| "Relay".to_owned());

            let port = u16::try_from(tcp_port)
                .ok()
                .filter(|&p| p > 0)
                .unwrap_or(DEFAULT_TCP_PORT);

            let state = Arc::new(SenderState::new());
            let Ok((video, audio, mux)) = create_media_pipelines(Arc::clone(&state)) else {
                log::error!("failed to create media pipelines");
                return Ok(JNI_FALSE);
            };

            if let Ok(mut vp) = VIDEO_PRODUCER.lock() {
                *vp = Some(video);
            }
            if let Ok(mut ap) = AUDIO_PRODUCER.lock() {
                *ap = Some(audio);
            }
            if let Ok(mut sr) = STATE_REF.lock() {
                *sr = Some(Arc::clone(&state));
            }

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let sink: Arc<dyn EventSink> = Arc::new(JniEventSink {
                jvm,
                callback: global_cb,
            });
            let cfg = ServerConfig {
                device_name: name,
                tcp_port: port,
                enable_mdns: true,
                enable_abstract_unix: true,
            };

            let thread = std::thread::Builder::new()
                .name("pocketcam-net".into())
                .spawn(move || {
                    let rt = match tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .enable_all()
                        .build()
                    {
                        Ok(r) => r,
                        Err(err) => {
                            log::error!("tokio runtime init failed: {err}");
                            return;
                        }
                    };

                    rt.block_on(async move {
                        match bind_listeners(&cfg).await {
                            Ok(listeners) => {
                                run_server(cfg, listeners, state, mux, sink, shutdown_rx).await;
                            }
                            Err(err) => {
                                log::error!("socket listener bind failed: {err}");
                            }
                        }
                    });
                });

            match thread {
                Ok(handle) => {
                    *engine_guard = Some(EngineRuntime {
                        shutdown_tx,
                        thread: Some(handle),
                    });
                    Ok(JNI_TRUE)
                }
                Err(err) => {
                    log::error!("failed to spawn pocketcam-net thread: {err}");
                    if let Ok(mut vp) = VIDEO_PRODUCER.lock() {
                        *vp = None;
                    }
                    if let Ok(mut ap) = AUDIO_PRODUCER.lock() {
                        *ap = None;
                    }
                    if let Ok(mut sr) = STATE_REF.lock() {
                        *sr = None;
                    }
                    Ok(JNI_FALSE)
                }
            }
        })
        .resolve::<LogErrorAndDefault>()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_pocketcam_NativeBridge_nativeShutdown<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) {
    unowned_env
        .with_env(|_env| -> jni::errors::Result<()> {
            if let Ok(mut sr) = STATE_REF.lock() {
                if let Some(state) = sr.as_ref() {
                    state.set_stream_mode(StreamMode::Idle);
                    state.notify.notify_one();
                }
                *sr = None;
            }
            if let Ok(mut engine_guard) = ENGINE.lock()
                && let Some(mut rt) = engine_guard.take()
            {
                let _ = rt.shutdown_tx.send(true);
                if let Some(handle) = rt.thread.take() {
                    let _ = handle.join();
                }
            }
            if let Ok(mut vp) = VIDEO_PRODUCER.lock() {
                *vp = None;
            }
            if let Ok(mut ap) = AUDIO_PRODUCER.lock() {
                *ap = None;
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_pocketcam_NativeBridge_nativePushVideoNal<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    buf: JByteBuffer<'caller>,
    offset: jint,
    len: jint,
    kind: jint,
    timestamp_us: jlong,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let Some(kind) = u8::try_from(kind)
                .ok()
                .and_then(|v| VideoFrameKind::try_from(v).ok())
            else {
                return Ok(());
            };

            let Ok(off) = usize::try_from(offset) else {
                return Ok(());
            };
            let Ok(length) = usize::try_from(len) else {
                return Ok(());
            };
            if length == 0 {
                return Ok(());
            }

            let ptr = env.get_direct_buffer_address(&buf)?;
            let cap = env.get_direct_buffer_capacity(&buf)?;
            if ptr.is_null() || off.saturating_add(length) > cap {
                return Ok(());
            }

            // SAFETY: Direct ByteBuffer memory `[ptr .. ptr + cap)` is valid for this JNI call,
            // and bounds `off + length <= cap` were checked immediately above.
            let slice = unsafe { std::slice::from_raw_parts(ptr.add(off), length) };
            let ts_us = (timestamp_us as u64) as u32;

            if let Ok(mut vp) = VIDEO_PRODUCER.lock()
                && let Some(prod) = vp.as_mut()
            {
                let _ = prod.push_nal(kind, ts_us, slice);
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_pocketcam_NativeBridge_nativePushAudioPcm<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    buf: JByteBuffer<'caller>,
    byte_len: jint,
    timestamp_us: jlong,
) {
    unowned_env
        .with_env(|env| -> jni::errors::Result<()> {
            let Ok(length) = usize::try_from(byte_len) else {
                return Ok(());
            };
            if length < 2 {
                return Ok(());
            }

            let ptr = env.get_direct_buffer_address(&buf)?;
            let cap = env.get_direct_buffer_capacity(&buf)?;
            if ptr.is_null() || length > cap {
                return Ok(());
            }

            // SAFETY: Direct ByteBuffer memory `[ptr .. ptr + cap)` is valid for this JNI call,
            // and `length <= cap` was verified immediately above.
            let slice = unsafe { std::slice::from_raw_parts(ptr, length) };
            let ts_us = (timestamp_us as u64) as u32;

            if let Ok(mut ap) = AUDIO_PRODUCER.lock()
                && let Some(prod) = ap.as_mut()
            {
                let _ = prod.push_pcm_le_bytes(slice, ts_us);
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_pocketcam_NativeBridge_nativeUpdateTelemetry<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
    min_ev: jint,
    max_ev: jint,
    max_zoom_x100: jint,
    active_lens: jint,
    battery_pct: jint,
    temp_celsius: jint,
) {
    unowned_env
        .with_env(|_env| -> jni::errors::Result<()> {
            let min_ev = min_ev.clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8;
            let max_ev = max_ev.clamp(i32::from(min_ev), i32::from(i8::MAX)) as i8;
            let max_zoom_x100 = max_zoom_x100.clamp(100, i32::from(u16::MAX)) as u16;
            let active_lens = u8::try_from(active_lens)
                .ok()
                .and_then(|v| CameraLens::try_from(v).ok())
                .unwrap_or(CameraLens::BackMain);
            let battery_pct = battery_pct.clamp(0, 100) as u8;
            let temp_celsius = temp_celsius.clamp(0, 255) as u8;

            if let Ok(sr) = STATE_REF.lock()
                && let Some(state) = sr.as_ref()
            {
                state.update_telemetry(Telemetry {
                    min_ev,
                    max_ev,
                    max_zoom_x100,
                    active_lens,
                    battery_pct,
                    temp_celsius,
                });
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_pocketcam_NativeBridge_nativeResetAudioEncoder<'caller>(
    mut unowned_env: EnvUnowned<'caller>,
    _class: JClass<'caller>,
) {
    unowned_env
        .with_env(|_env| -> jni::errors::Result<()> {
            if let Ok(mut ap) = AUDIO_PRODUCER.lock()
                && let Some(prod) = ap.as_mut()
            {
                prod.reset();
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>();
}
