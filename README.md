<div align="center">

<img src="relay-icon.png" alt="Relay application icon" width="112" height="112">

# Relay

**Turn an Android phone into a low-latency webcam and microphone for your desktop.**

[![Rust](https://img.shields.io/badge/Rust-Edition%202024-orange?logo=rust)](https://www.rust-lang.org/)
[![Status](https://img.shields.io/badge/status-in%20development-yellow)](#project-status)
[![Platforms](https://img.shields.io/badge/platform-Windows%20%7C%20Linux-lightgrey)](#platform-support)
[![Protocol](https://img.shields.io/badge/wire%20protocol-PC%20v1-blue)](PRD.md#4-binary-wire-protocol-specification-pocketcam-proto)
[![Workspace](https://img.shields.io/badge/workspace-Cargo-DEA584?logo=rust)](Cargo.toml)

</div>

Relay is a Rust-first project for streaming camera video and microphone audio from an Android phone to a Windows or Linux desktop. The design prioritizes low latency, predictable resource use, and a small native codebase.

> **Development status:** Relay is an early-stage project. The protocol crate and desktop audio-processing library are implemented; the Android application, network transport, desktop application UI, and video pipeline are not yet available. See [Project Status](#project-status) before trying to use it as a webcam.

## Contents

- [Highlights](#highlights)
- [Project Status](#project-status)
- [Architecture](#architecture)
- [Workspace](#workspace)
- [Requirements](#requirements)
- [Build and Test](#build-and-test)
- [Running Relay](#running-relay)
- [Platform Support](#platform-support)
- [Protocol Overview](#protocol-overview)
- [Contributing](#contributing)
- [License](#license)

## Highlights

- **Shared binary protocol:** 12-byte, big-endian packet framing with bounded payload sizes and typed packet and command definitions.
- **Low-copy framing:** protocol frame decoding returns payload bytes backed by the input buffer.
- **Desktop audio foundation:** Opus decoding, 48 kHz mono processing, and a lock-free ring-buffer pipeline.
- **Selectable DSP:** Raw, Clean (RNNoise), and Studio (RNNoise, noise gate, and soft limiter) modes.
- **Native Rust workspace:** independent protocol and desktop crates, built and tested with Cargo.

The highlights above describe code present in the repository today. Product capabilities in the PRD that are not implemented yet are listed separately below.

## Project Status

| Area | Status | Notes |
| --- | --- | --- |
| `pocketcam-proto` | Implemented | Packet header, framing, payloads, commands, shared types, and unit tests. |
| Desktop audio | Partially implemented | Opus decoder, DSP chain, lock-free queue, and `cpal` output stream/device enumeration are present, but the desktop crate currently has compile errors. |
| Desktop executable and UI | Planned | The desktop crate is currently a Rust library; there is no application binary to launch. |
| Android sender | Planned | No Android/Gradle project or Android Rust core is present yet. |
| USB/Wi-Fi transport and discovery | Planned | ADB forwarding, TCP streaming, and mDNS discovery are specified in the PRD, not implemented. |
| Video decode and virtual camera | Planned | No H.264 receiver or virtual camera backend is present yet. |
| Virtual microphone integration | Partial foundation | Audio can be sent to a selected host output device; dedicated platform virtual-device setup/integration is not complete. |

Milestones and detailed target requirements are tracked in [PRD.md](PRD.md).

## Architecture

The intended end-to-end data path is:

```text
Android phone (planned)                         Desktop (partial)
┌────────────────────────┐                     ┌──────────────────────────┐
│ Camera2 -> H.264 encode │ -- video packets ->│ H.264 decode -> preview  │
│ AudioRecord -> Opus     │ -- audio packets ->│ Opus -> DSP -> audio out │
└────────────────────────┘       transport      └──────────────────────────┘
                       USB ADB or Wi-Fi (planned)
```

The current Rust workspace contains the protocol and audio components only. The diagram represents the target architecture, not a fully working application.

## Workspace

```text
.
├── Cargo.toml                    # Rust workspace
├── PRD.md                        # Product requirements and wire protocol specification
└── crates/
    ├── pocketcam-proto/          # Shared packet framing and protocol types
    └── pocketcam-desktop/        # Desktop audio decoder, DSP, and output components
```

### Crates

- [`pocketcam-proto`](crates/pocketcam-proto): protocol header/frame encoding and decoding, packet payloads, command types, stream modes, and telemetry.
- [`pocketcam-desktop`](crates/pocketcam-desktop): Opus audio decoding, fixed-frame DSP, lock-free audio buffering, and host output-device support.

## Requirements

- A current **stable Rust** toolchain with Cargo. The workspace uses Rust Edition 2024; install Rust using [rustup](https://rustup.rs/).
- A native C/C++ build toolchain and **CMake**. The Opus dependency builds its native codec as part of the Cargo build.
- **Linux only:** ALSA development headers and `pkg-config` are required by the current `cpal` audio backend.

### Windows

Use Windows 10/11 with the **MSVC** Rust toolchain and [Visual Studio Build Tools](https://visualstudio.microsoft.com/downloads/) with the C++ build tools installed. Install [CMake](https://cmake.org/download/) and ensure `cmake` is available on `PATH`.

Confirm the Rust target:

```powershell
rustup show
```

If needed, install the stable MSVC toolchain:

```powershell
rustup toolchain install stable-x86_64-pc-windows-msvc
rustup default stable-x86_64-pc-windows-msvc
```

### Linux

Install a C/C++ toolchain, CMake, `pkg-config`, and ALSA development files using your distribution's package manager.

**Arch Linux / CachyOS:**

```bash
sudo pacman -S --needed base-devel cmake pkgconf alsa-lib
```

**Ubuntu / Debian:**

```bash
sudo apt update
sudo apt install build-essential cmake pkg-config libasound2-dev
```

## Build and Test

Run commands from the repository root. The full workspace build and test commands are included below, but **currently fail** because the desktop crate has unresolved `cpal` API mismatches and a test setup type error. The protocol crate builds independently and its tests currently pass.

### Windows (PowerShell)

```powershell
cargo check --workspace
cargo test --workspace
cargo fmt --all -- --check
```

To build optimized libraries:

```powershell
cargo build --workspace --release
```

### Linux (Bash)

```bash
cargo check --workspace
cargo test --workspace
cargo fmt --all -- --check
```

To build optimized libraries:

```bash
cargo build --workspace --release
```

Run only the protocol crate tests with:

```sh
cargo test -p pocketcam-proto
```

This protocol-only test command currently passes (17 unit tests). Re-run the workspace checks after the desktop compile errors are fixed.

Cargo places build artifacts under `target/`. The repository `.gitignore` excludes this directory.

## Running Relay

There is no runnable desktop application yet: `pocketcam-desktop` currently builds as a library and the workspace has no binary target. Consequently, `cargo run` is not available at this stage. The commands in [Build and Test](#build-and-test) compile and test the implemented components.

There is also no Android project to install or run on a phone. Android, transport, UI, and video instructions will be added when those milestones are implemented.

## Platform Support

| Platform | Current state | Target from the PRD |
| --- | --- | --- |
| Windows 10/11 x64 | Workspace build is currently blocked by desktop crate compile errors. | Primary desktop receiver, WASAPI audio, and virtual camera integration. |
| Arch Linux / CachyOS x64 | Workspace build is currently blocked by desktop crate compile errors; ALSA development files are also required. | Desktop receiver, PipeWire audio, and `v4l2loopback` camera output. |
| Android ARM64 | Not currently buildable from this repository. | Broad support for the latest stable Android release and compatible devices; minimum API level and device compatibility matrix are still to be defined. |

Hardware acceleration, virtual camera devices, wireless discovery, and Android background behavior remain planned work; their availability is not implied by a successful workspace build.

## Protocol Overview

Each packet begins with a fixed **12-byte header**, followed by a payload. Multi-byte integers are big-endian.

| Offset | Size | Field |
| --- | ---: | --- |
| 0 | 2 bytes | Magic bytes: `PC` (`0x50 0x43`) |
| 2 | 1 byte | Protocol version (`0x01`) |
| 3 | 1 byte | Packet type |
| 4 | 4 bytes | Monotonic timestamp in microseconds (`u32`) |
| 8 | 4 bytes | Payload length (`u32`, maximum 16 MiB) |

Packet types cover video, audio, control commands, telemetry, and ping/pong. See [PRD section 4](PRD.md#4-binary-wire-protocol-specification-pocketcam-proto) and [`pocketcam-proto`](crates/pocketcam-proto/src/lib.rs) for the current definitions and implementation.

## Contributing

Contributions and issue reports are welcome. Before opening a pull request:

1. Keep changes scoped to the relevant crate and follow its existing Rust style.
2. Run `cargo fmt --all -- --check` and `cargo test --workspace`.
3. For protocol changes, update the protocol definitions and tests together, and keep `PRD.md` in sync when the wire format changes.
4. Describe platform-specific prerequisites and behavior in the pull request.

Please open an issue first for large architectural changes so the implementation can be aligned with the PRD and milestone order.

## License

No license has been declared in this repository yet. Until a license file or license declaration is added, do not assume that the source is available for reuse under an open-source license.
