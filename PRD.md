# PRODUCT REQUIREMENTS DOCUMENT (PRD)

**Project Name:** Relay (`pocketcam` workspace identifier)  
**Android App Display Name:** Relay  
**Version:** 1.0.0-spec  
**Architecture Paradigm:** Rust-First, Zero-Copy Hardware Pipeline, Deterministic Low-Latency  
**Target Hardware (Sender):** Android smartphones with Camera2, H.264 MediaCodec, and AudioRecord support; ARM64 (`arm64-v8a`) is the initial native target  
**Target Android OS (Sender):** Latest stable Android release, with backward compatibility and minimum API level to be defined  
**Target OS (Receiver):** Windows 10/11 (Priority 1) & Arch Linux / CachyOS (Priority 2)

---

## 1. STRICT DIRECTIVES FOR AI CODING AGENT (ANTI-HALLUCINATION RULES)

AI Agent **MUST** obey the following constraints throughout all code generation steps:

1. **NO Invented Crates or APIs:** Only use verified, mature crates explicitly listed in Section 3. Do NOT guess method signatures; adhere strictly to standard Rust idioms and documented APIs.
2. **NO Heavy Abstractions or Bloat:** Do NOT use Jetpack Compose, React/Electron, Tauri, or WebViews. Desktop UI MUST use immediate-mode GPU rendering (`eframe`/`egui` + `wgpu`). Android UI MUST use pure lightweight `View`/XML with a black AMOLED screen mode.
3. **Strict Resource Isolation:** When operating in `MicOnly` mode, camera hardware and video encoders MUST NOT be initialized. When operating in `WebcamOnly` mode, audio hardware and Opus encoders MUST NOT be initialized.
4. **Zero-Allocation Hot Paths:** The audio/video streaming loops MUST NOT perform heap allocations (`Vec::new`, `String::from`, `Box::new`) per frame. Pre-allocate ring buffers (`rtrb`) and reusable byte buffers (`bytes::BytesMut`) at session initialization.
5. **Compile-Time Verification:** After generating each crate, verify compilation using `cargo check` before moving to the next module.

---

## 2. SYSTEM ARCHITECTURE OVERVIEW

Relay transforms an Android smartphone into an ultra-low-latency, broadcast-grade USB/Wireless Webcam and Microphone.

```text
+-------------------------------------------------------------------+
|             ANDROID SENDER (ARM64 smartphones)                   |
|                                                                   |
|  [Camera2 API] ---> (Hardware Surface) ---> [MediaCodec H.264]    |
|        ^                                           | (Zero-Copy)  |
|   (Control JNI)                                    v              |
|  [AudioRecord 48kHz] ---> (JNI RingBuffer) ---> [Rust NDK Engine] |
|                                                    | (Opus + Mux) |
+----------------------------------------------------|--------------+
                                                     |
                    +--------------------------------+
                    | Transport Layer:
                    | 1. USB: ADB Forward (Abstract Unix Socket)
                    | 2. Wi-Fi: TCP_NODELAY + mDNS Auto-Discovery
                    v
+-------------------------------------------------------------------+
|             DESKTOP RECEIVER (Windows 11 / CachyOS)               |
|                                                                   |
|  [Socket Demuxer] ---> Video NAL Queue ---> [HW H.264 Decoder]    |
|         |                                          |              |
|         |                                  +-------+-------+      |
|         |                                  |               |      |
|         |                                  v               v      |
|         |                           [egui Preview]  [Virtual Cam] |
|         |                                                         |
|         +------------> Audio Opus Queue ---> [Opus Decoder]       |
|                                                    |              |
|                                                    v              |
|                                        [Rust DSP: RNNoise + Gate] |
|                                                    |              |
|                                                    v              |
|                                             [Virtual Microphone]  |
+-------------------------------------------------------------------+
```

---

## 3. APPROVED TECH STACK & DEPENDENCIES

### 3.1 Workspace Structure

```text
pocketcam/
├── Cargo.toml                  # Workspace root (resolver = "2")
├── crates/
│   ├── pocketcam-proto/        # Pure Rust binary protocol, framing, state types
│   ├── pocketcam-android-core/ # Rust cdylib (.so) compiled via cargo-ndk
│   └── pocketcam-desktop/      # Cross-platform desktop receiver & UI
└── android/                    # Gradle project (Kotlin thin hardware wrapper)
    ├── app/src/main/java/com/pocketcam/
    │   ├── MainActivity.kt
    │   ├── StreamForegroundService.kt
    │   ├── CameraController.kt
    │   ├── AudioController.kt
    │   └── NativeBridge.kt
    └── app/src/main/jniLibs/arm64-v8a/libpocketcam_android_core.so
```

### 3.2 Approved Rust Crates (`Cargo.toml` Reference)

- **Async & Networking:** `tokio` (features: `rt-multi-thread`, `net`, `io-util`, `sync`, `time`, `macros`), `bytes`
- **Lock-Free Concurrency:** `rtrb` (Single-Producer Single-Consumer ring buffers for real-time audio/video)
- **Audio Codec & DSP:**
  - `opus` (or `audiopus`) — 48kHz, Mono/Stereo, 10ms/20ms frames, `APPLICATION_VOIP` / `LOWDELAY`
  - `nnnoiseless` — Pure Rust port of RNNoise (48kHz, 480-sample / 10ms frames) for real-time AI noise suppression
- **Video Decoding (Desktop):** `ffmpeg-next` (with hardware acceleration probing: `d3d11va` on Windows, `vaapi`/`nvdec` on Linux) OR `openh264` as software fallback
- **Desktop GUI & Rendering:** `eframe` (with `wgpu` backend), `egui`
- **Desktop Audio I/O:** `cpal` (WASAPI on Windows, ALSA/PipeWire on Linux)
- **Service Discovery:** `mdns-sd` (Zero-conf LAN discovery `_pocketcam._tcp.local.`)
- **Android NDK Bridge:** `jni`, `android_logger`, `log`
- **Platform Specific:**
  - Windows: `windows` crate (Win32, Shared Memory for OBS Virtual Cam, Process execution for `adb`)
  - Linux: `v4l` / `nix` (`ioctl` for writing to `/dev/videoX` `v4l2loopback`), `pipewire` (native PipeWire virtual source node)
- **Error Handling:** `thiserror` (in libraries), `anyhow` (in desktop binary)

---

## 4. BINARY WIRE PROTOCOL SPECIFICATION (`pocketcam-proto`)

All multi-byte integers MUST use **Big-Endian** byte order. Every packet on the wire consists of a fixed **12-byte header** followed by a variable-length payload.

### 4.1 Packet Header Layout (12 Bytes)

| Offset | Size | Field          | Type      | Description                                                                    |
| :----- | :--- | :------------- | :-------- | :----------------------------------------------------------------------------- |
| `0`    | 2 B  | `magic`        | `[u8; 2]` | Fixed magic bytes: `[0x50, 0x43]` (`"PC"`)                                     |
| `2`    | 1 B  | `version`      | `u8`      | Protocol version: `0x01`                                                       |
| `3`    | 1 B  | `packet_type`  | `u8`      | `0x01`=Video, `0x02`=Audio, `0x03`=Command, `0x04`=Telemetry, `0x05`=Ping/Pong |
| `4`    | 4 B  | `timestamp_us` | `u32`     | Relative monotonic timestamp in microseconds (wraps safely)                    |
| `8`    | 4 B  | `payload_len`  | `u32`     | Length of payload in bytes (Max `16_777_216` / 16 MB)                          |

### 4.2 Payload Definitions

#### A. Video Packet (`0x01`)

- Byte `0`: `flags` (`0x01` = Keyframe/IDR, `0x02` = SPS/PPS Config Packet, `0x00` = P-Frame)
- Bytes `1..N`: Raw H.264 Annex-B NAL unit stream (`00 00 00 01 ...`).

#### B. Audio Packet (`0x02`)

- Byte `0`: `frame_duration_ms` (`10` or `20`)
- Bytes `1..N`: Raw Opus encoded packet (48kHz, Mono).

#### C. Control Command (`0x03` — Desktop -> Android)

Byte `0` is `CommandId`, followed by command-specific parameters:

- `0x01` **`SetStreamMode`**: `[mode: u8]` (`0=Idle, 1=WebcamOnly, 2=MicOnly, 3=Hybrid`)
- `0x02` **`SwitchCamera`**: `[lens: u8]` (`0=BackMain, 1=Front`)
- `0x03` **`SetVideoConfig`**: `[width: u16, height: u16, fps: u8, bitrate_kbps: u16]`
- `0x04` **`SetExposureMode`**: `[is_manual: u8, ev_step: i8]` (Range e.g. `-12` to `+12`)
- `0x05` **`SetFocus`**: `[mode: u8, norm_x: u16, norm_y: u16]` (`0=ContinuousAuto, 1=TouchTrigger, 2=LockCurrent`; coords scaled `0..10000`)
- `0x06` **`SetWhiteBalance`**: `[is_manual: u8, kelvin: u16]` (`2800K..7500K`)
- `0x07` **`SetZoom`**: `[zoom_ratio_x100: u16]` (`100` = 1.0x up to `400` = 4.0x)
- `0x08` **`SetMicSource`**: `[source: u8]` (`0=Auto, 1=BottomMainMic, 2=TopSecondaryMic`)

#### D. Telemetry & Capabilities (`0x04` — Android -> Desktop)

Sent immediately upon connection and whenever camera lenses switch:

- `[min_ev: i8, max_ev: i8, max_zoom_x100: u16, active_lens: u8, battery_pct: u8, temp_celsius: u8]`

---

## 5. FUNCTIONAL REQUIREMENTS & MODULE DETAILS

### 5.1 Android Sender (`android` + `pocketcam-android-core`)

1. **Low-Latency H.264 Hardware Encoder (`CameraController.kt`):**
   - Use `android.hardware.camera2` paired with `MediaCodec.createEncoderByType("video/avc")`.
   - Feed `MediaCodec.createInputSurface()` directly as the target `Surface` in `CameraCaptureSession` (Zero-copy GPU path; do NOT use `ImageReader` YUV conversion).
   - Configure `MediaFormat` for minimal latency:
     - `KEY_COLOR_FORMAT = COLOR_FormatSurface`
     - `KEY_BITRATE_MODE = BITRATE_MODE_CBR`
     - `KEY_I_FRAME_INTERVAL = 1` (1 keyframe per second for fast recovery)
     - `KEY_MAX_B_FRAMES = 0` (Strictly disable B-Frames to eliminate reordering delay)
     - `KEY_LATENCY = 1` and `KEY_PRIORITY = 0` (Realtime priority)
   - Emit SPS/PPS config buffers immediately when `MediaCodec.BUFFER_FLAG_CODEC_CONFIG` is triggered.
2. **Real-Time Camera Control (`Camera2` CaptureRequest):**
   - Maintain a reusable `CaptureRequest.Builder`. When `SetExposureMode`, `SetFocus`, `SetWhiteBalance`, or `SetZoom` arrives from Rust JNI:
     - Update `CONTROL_AE_EXPOSURE_COMPENSATION` (clamped to `CameraCharacteristics.CONTROL_AE_COMPENSATION_RANGE`).
     - For Focus Lock: Trigger `CONTROL_AF_TRIGGER_START` on `CONTROL_AF_REGIONS` (metering rectangle calculated from `norm_x`, `norm_y`), wait for `CONTROL_AF_STATE_FOCUSED_LOCKED`, then set `CONTROL_AF_MODE_OFF` (or `CONTROL_AE_LOCK = true`).
     - For Zoom: Compute `Rect` crop region centered on `SENSOR_INFO_ACTIVE_ARRAY_SIZE`.
     - Call `captureSession.setRepeatingRequest(...)` without tearing down the session.
3. **Microphone Capture & Selection (`AudioController.kt`):**
   - Capture PCM 16-bit (`ENCODING_PCM_16BIT`), `48000 Hz`, `CHANNEL_IN_MONO` with buffer size equal to `AudioRecord.getMinBufferSize(...)`.
   - Support switching between bottom main mic (`MediaRecorder.AudioSource.UNPROCESSED` or `CAMCORDER`) and secondary top mic via `AudioRecord.setPreferredDevice(AudioDeviceInfo)` (`TYPE_BUILTIN_MIC`).
   - Pass raw PCM slices via direct `ByteBuffer` to Rust JNI (`nativePushAudioPcm`), where Rust encodes them into Opus 10ms frames (480 samples).
4. **Android Background & Screen-Off Operation:**
   - Run all capture and socket operations inside `StreamForegroundService` declared with `android:foregroundServiceType="camera|microphone"` in `AndroidManifest.xml`.
   - Acquire `PowerManager.PARTIAL_WAKE_LOCK` and `WifiManager.WifiLock` (`WIFI_MODE_FULL_LOW_LATENCY`) when streaming starts; release cleanly on stop.
   - Provide an **AMOLED Blackout Mode** in `MainActivity.kt` (sets window brightness to `0.01f` and pure `#000000` background with a double-tap gesture to unlock) so the phone stays cool while remaining in foreground, AND ensure streaming continues uninterrupted when the physical Power button turns the screen off.
   - Provide platform-aware guidance for battery optimization and background/autostart permissions where available. OEM-specific settings must be optional and have a graceful fallback.

### 5.2 Desktop Receiver (`pocketcam-desktop`)

1. **Transport & Auto-Connection Manager:**
   - **USB ADB Mode (Default Priority):** Background task polls `adb devices` every 1.5s. When an authorized device is detected, automatically executes `adb forward tcp:19876 localabstract:pocketcam_sock` and connects to `127.0.0.1:19876` with `TCP_NODELAY = true`.
   - **Wireless Mode:** Listens for mDNS service `_pocketcam._tcp.local.` via `mdns-sd` and displays discovered devices in the UI for 1-click connection.
2. **Real-Time Audio DSP Pipeline (100% Rust):**
   - Decode incoming Opus packets into `f32` samples (`48000 Hz`, normalized `-1.0..1.0`).
   - Process in fixed chunks of **480 samples (10.0 ms)** required by `nnnoiseless::DenoiseState`.
   - Support 3 selectable DSP modes (`AudioDspMode`):
     - `Raw`: Gain adjustment only.
     - `Clean`: `DenoiseState::process_frame` (RNNoise AI noise suppression) + Gain.
     - `Studio`: `DenoiseState::process_frame` + smooth RMS **Noise Gate** (configurable threshold `-60 dB` to `-10 dB`, fast attack `5ms`, smooth release `80ms`) + Soft Limiter (`-0.5 dBFS` ceiling).
   - Push processed `f32` audio into a lock-free `rtrb` ring buffer consumed by the `cpal` output callback routed to the virtual microphone device (e.g., `CABLE Input` on Windows, `Relay Virtual Mic` PipeWire node on Linux).
3. **Hardware Video Decoding & Virtual Camera Output:**
   - Decode incoming H.264 Annex-B NAL units using hardware acceleration (`D3D11VA` on Windows, `VAAPI`/`NVDEC` on Linux, fallback to `openh264`).
   - Apply GPU mirror/flip transformation if toggled by the user.
   - **Freeze-Frame on Camera Switch:** Retain the last valid decoded frame in the virtual camera buffer while `SwitchCamera` rebinds the Android sensor (~300ms) so external apps (Zoom, OBS, Discord, Browser) never lose video sync.
   - **Virtual Camera Output:**
     - **Windows (Priority 1):** Write NV12/RGBA frames into OBS Virtual Camera shared-memory interface (compatible with standard OBS VirtualCam driver without running OBS Studio) or DirectShow source filter.
     - **Arch/CachyOS (Priority 2):** Write YUYV/NV12 frames directly to `/dev/videoX` (`v4l2loopback`) via `VIDIOC_S_FMT` and `write()`.
4. **Lightweight Minimalist UI (`egui` + `wgpu`):**
   - Target memory footprint: **< 35 MB RAM** idle/streaming; **< 2% CPU** on modern desktop.
   - Clean preview viewport with collapsible side/overlay HUD controls:
     - Connection status badge (`USB ADB` / `Wi-Fi` / `Disconnected`), latency telemetry (`ms`), FPS counter.
     - Mode selector pills: `[Webcam]` | `[Mic]` | `[Hybrid]`.
     - Video controls: `[Switch Cam]`, Resolution/FPS dropdown (`480p60`, `720p60`, `1080p30`, `1080p60`), `[Mirror]`, `[Auto / Manual]` toggle -> `EV Slider`, `Focus Lock` button (plus click-on-preview to focus), `WB Kelvin Slider`, `Zoom Slider`.
     - Audio controls: `[Mute]`, Mic Source dropdown (`Auto`, `Bottom`, `Top`), DSP Mode (`[Raw]`, `[Clean]`, `[Studio]`), `Gain Slider`, `Noise Gate Slider`, and real-time peak VU meter.

---

## 6. DEVELOPMENT MILESTONES (EXECUTION ORDER FOR AI AGENT)

Execute strictly in sequence. Do not skip ahead until each milestone builds cleanly:

1. **Milestone 1 — Workspace & Binary Protocol (`pocketcam-proto`):**
   - Initialize root `Cargo.toml` and `crates/pocketcam-proto`.
   - Implement packet header encoding/decoding, `CommandId`, `StreamMode`, `AudioDspMode`, `Telemetry`, and comprehensive unit tests (`cargo test -p pocketcam-proto`).
2. **Milestone 2 — Desktop Audio DSP & Virtual Mic Engine (`pocketcam-desktop` Audio):**
   - Implement Opus decoder, 480-sample frame accumulator, `nnnoiseless` RNNoise processor, RMS Noise Gate, Gain/Limiter, and `cpal` device selector/output stream.
3. **Milestone 3 — Desktop Video Decoder, Preview UI & Windows Virtual Cam (`pocketcam-desktop` Video & UI):**
   - Implement H.264 decoder, `eframe`/`wgpu` preview renderer with interactive click-to-focus & HUD sliders, ADB auto-forwarder, mDNS browser, and Windows Virtual Camera sink.
4. **Milestone 4 — Android Rust NDK Core (`pocketcam-android-core`):**
   - Implement dual-listener server (Abstract Unix Socket `pocketcam_sock` for ADB + TCP socket + mDNS broadcaster), lock-free packet multiplexer, Opus encoder, and C-ABI JNI functions (`Java_com_pocketcam_NativeBridge_*`). Configure build for `aarch64-linux-android`.
5. **Milestone 5 — Android Kotlin Wrapper (`android`):**
   - Implement `StreamForegroundService`, `CameraController` (`Camera2` -> `MediaCodec` zero-copy), `AudioController` (`AudioRecord`), `WakeLock`/`WifiLock`, and AMOLED blackout UI.
6. **Milestone 6 — Linux Arch/CachyOS Native Backend (`pocketcam-desktop` Linux):**
   - Add `#[cfg(target_os = "linux")]` backends for `/dev/videoX` (`v4l2loopback`) output and native `pipewire` virtual microphone source node.
