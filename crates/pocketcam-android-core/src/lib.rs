//! PocketCam Android NDK core (`cdylib` + `rlib`).
//!
//! Provides zero-allocation lock-free H.264/Opus multiplexing, dual ADB abstract Unix socket
//! + Wi-Fi TCP listener, `_pocketcam._tcp.local.` mDNS broadcasting, and JNI callbacks.

#[cfg(target_os = "android")]
mod jni_bridge;
pub mod mux;
pub mod server;
