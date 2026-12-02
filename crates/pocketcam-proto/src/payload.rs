use bytes::{BufMut, BytesMut};

use crate::header::put_frame;
use crate::{
    CameraLens, CommandId, FocusMode, FrameDuration, MicSource, PacketHeader, PacketType,
    ProtoError, StreamMode, VideoFrameKind,
};

pub const NORM_COORD_MAX: u16 = 10_000;
pub const WB_KELVIN_MIN: u16 = 2_800;
pub const WB_KELVIN_MAX: u16 = 7_500;
pub const ZOOM_X100_MIN: u16 = 100;
pub const ZOOM_X100_MAX: u16 = 400;

/// Video payload (PRD §4.2.A). `data` is a raw H.264 Annex-B NAL stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoPayload<'a> {
    pub kind: VideoFrameKind,
    pub data: &'a [u8],
}

impl<'a> VideoPayload<'a> {
    pub fn decode(p: &'a [u8]) -> Result<Self, ProtoError> {
        let (&flag, data) = p
            .split_first()
            .ok_or(ProtoError::Truncated { needed: 1, got: 0 })?;
        Ok(Self {
            kind: VideoFrameKind::try_from(flag)?,
            data,
        })
    }

    pub fn encode(&self, timestamp_us: u32, dst: &mut BytesMut) -> Result<(), ProtoError> {
        put_frame(
            dst,
            PacketType::Video,
            timestamp_us,
            &[self.kind.into()],
            self.data,
        )
    }
}

/// Audio payload (PRD §4.2.B). `opus` is one Opus packet, 48 kHz mono.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPayload<'a> {
    pub duration: FrameDuration,
    pub opus: &'a [u8],
}

impl<'a> AudioPayload<'a> {
    pub fn decode(p: &'a [u8]) -> Result<Self, ProtoError> {
        let (&dur, opus) = p
            .split_first()
            .ok_or(ProtoError::Truncated { needed: 1, got: 0 })?;
        Ok(Self {
            duration: FrameDuration::try_from(dur)?,
            opus,
        })
    }

    pub fn encode(&self, timestamp_us: u32, dst: &mut BytesMut) -> Result<(), ProtoError> {
        put_frame(
            dst,
            PacketType::Audio,
            timestamp_us,
            &[self.duration.into()],
            self.opus,
        )
    }
}

/// Control command, Desktop -> Android (PRD §4.2.C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    SetStreamMode(StreamMode),
    SwitchCamera(CameraLens),
    SetVideoConfig {
        width: u16,
        height: u16,
        fps: u8,
        bitrate_kbps: u16,
    },
    SetExposureMode {
        is_manual: bool,
        ev_step: i8,
    },
    /// Coordinates in `0..=NORM_COORD_MAX`.
    SetFocus {
        mode: FocusMode,
        norm_x: u16,
        norm_y: u16,
    },
    /// `kelvin` in `WB_KELVIN_MIN..=WB_KELVIN_MAX`.
    SetWhiteBalance {
        is_manual: bool,
        kelvin: u16,
    },
    /// `zoom_ratio_x100` in `ZOOM_X100_MIN..=ZOOM_X100_MAX`.
    SetZoom {
        zoom_ratio_x100: u16,
    },
    SetMicSource(MicSource),
}

/// Largest command payload: SetVideoConfig = id + 2 + 2 + 1 + 2.
const MAX_COMMAND_LEN: usize = 8;

impl Command {
    pub const fn id(&self) -> CommandId {
        match self {
            Self::SetStreamMode(_) => CommandId::SetStreamMode,
            Self::SwitchCamera(_) => CommandId::SwitchCamera,
            Self::SetVideoConfig { .. } => CommandId::SetVideoConfig,
            Self::SetExposureMode { .. } => CommandId::SetExposureMode,
            Self::SetFocus { .. } => CommandId::SetFocus,
            Self::SetWhiteBalance { .. } => CommandId::SetWhiteBalance,
            Self::SetZoom { .. } => CommandId::SetZoom,
            Self::SetMicSource(_) => CommandId::SetMicSource,
        }
    }

    /// Range-checks fields so invalid commands are rejected before hitting the wire.
    pub fn validate(&self) -> Result<(), ProtoError> {
        match *self {
            Self::SetVideoConfig {
                width,
                height,
                fps,
                bitrate_kbps,
            } => {
                nonzero("width", width)?;
                nonzero("height", height)?;
                nonzero("fps", fps.into())?;
                nonzero("bitrate_kbps", bitrate_kbps)
            }
            Self::SetFocus { norm_x, norm_y, .. } => {
                in_range("norm_x", norm_x, 0, NORM_COORD_MAX)?;
                in_range("norm_y", norm_y, 0, NORM_COORD_MAX)
            }
            Self::SetWhiteBalance { kelvin, .. } => {
                in_range("kelvin", kelvin, WB_KELVIN_MIN, WB_KELVIN_MAX)
            }
            Self::SetZoom { zoom_ratio_x100 } => in_range(
                "zoom_ratio_x100",
                zoom_ratio_x100,
                ZOOM_X100_MIN,
                ZOOM_X100_MAX,
            ),
            Self::SetStreamMode(_)
            | Self::SwitchCamera(_)
            | Self::SetExposureMode { .. }
            | Self::SetMicSource(_) => Ok(()),
        }
    }

    pub fn encode(&self, timestamp_us: u32, dst: &mut BytesMut) -> Result<(), ProtoError> {
        self.validate()?;
        let mut buf = [0u8; MAX_COMMAND_LEN];
        let mut w = &mut buf[..];
        w.put_u8(self.id().into());
        match *self {
            Self::SetStreamMode(mode) => w.put_u8(mode.into()),
            Self::SwitchCamera(lens) => w.put_u8(lens.into()),
            Self::SetVideoConfig {
                width,
                height,
                fps,
                bitrate_kbps,
            } => {
                w.put_u16(width);
                w.put_u16(height);
                w.put_u8(fps);
                w.put_u16(bitrate_kbps);
            }
            Self::SetExposureMode { is_manual, ev_step } => {
                w.put_u8(is_manual.into());
                w.put_i8(ev_step);
            }
            Self::SetFocus {
                mode,
                norm_x,
                norm_y,
            } => {
                w.put_u8(mode.into());
                w.put_u16(norm_x);
                w.put_u16(norm_y);
            }
            Self::SetWhiteBalance { is_manual, kelvin } => {
                w.put_u8(is_manual.into());
                w.put_u16(kelvin);
            }
            Self::SetZoom { zoom_ratio_x100 } => w.put_u16(zoom_ratio_x100),
            Self::SetMicSource(src) => w.put_u8(src.into()),
        }
        let len = MAX_COMMAND_LEN - w.len();
        put_frame(dst, PacketType::Command, timestamp_us, &buf[..len], &[])
    }

    pub fn decode(p: &[u8]) -> Result<Self, ProtoError> {
        let (&id, args) = p
            .split_first()
            .ok_or(ProtoError::Truncated { needed: 1, got: 0 })?;
        let id = CommandId::try_from(id)?;
        let expected = match id {
            CommandId::SetStreamMode | CommandId::SwitchCamera | CommandId::SetMicSource => 1,
            CommandId::SetExposureMode | CommandId::SetZoom => 2,
            CommandId::SetWhiteBalance => 3,
            CommandId::SetFocus => 5,
            CommandId::SetVideoConfig => 7,
        };
        if args.len() != expected {
            return Err(ProtoError::InvalidLength {
                expected: expected + 1,
                got: p.len(),
            });
        }
        let u16_at = |i: usize| u16::from_be_bytes([args[i], args[i + 1]]);
        let cmd = match id {
            CommandId::SetStreamMode => Self::SetStreamMode(StreamMode::try_from(args[0])?),
            CommandId::SwitchCamera => Self::SwitchCamera(CameraLens::try_from(args[0])?),
            CommandId::SetVideoConfig => Self::SetVideoConfig {
                width: u16_at(0),
                height: u16_at(2),
                fps: args[4],
                bitrate_kbps: u16_at(5),
            },
            CommandId::SetExposureMode => Self::SetExposureMode {
                is_manual: bool_from("is_manual", args[0])?,
                ev_step: i8::from_be_bytes([args[1]]),
            },
            CommandId::SetFocus => Self::SetFocus {
                mode: FocusMode::try_from(args[0])?,
                norm_x: u16_at(1),
                norm_y: u16_at(3),
            },
            CommandId::SetWhiteBalance => Self::SetWhiteBalance {
                is_manual: bool_from("is_manual", args[0])?,
                kelvin: u16_at(1),
            },
            CommandId::SetZoom => Self::SetZoom {
                zoom_ratio_x100: u16_at(0),
            },
            CommandId::SetMicSource => Self::SetMicSource(MicSource::try_from(args[0])?),
        };
        cmd.validate()?;
        Ok(cmd)
    }
}

/// Device capabilities + status, Android -> Desktop (PRD §4.2.D).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Telemetry {
    pub min_ev: i8,
    pub max_ev: i8,
    pub max_zoom_x100: u16,
    pub active_lens: CameraLens,
    /// `0..=100`.
    pub battery_pct: u8,
    pub temp_celsius: u8,
}

impl Telemetry {
    pub const ENCODED_LEN: usize = 7;

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.min_ev > self.max_ev {
            return Err(ProtoError::InvalidField {
                field: "min_ev",
                value: self.min_ev.into(),
            });
        }
        in_range("max_zoom_x100", self.max_zoom_x100, ZOOM_X100_MIN, u16::MAX)?;
        in_range("battery_pct", self.battery_pct.into(), 0, 100)
    }

    pub fn encode(&self, timestamp_us: u32, dst: &mut BytesMut) -> Result<(), ProtoError> {
        self.validate()?;
        let mut buf = [0u8; Self::ENCODED_LEN];
        let mut w = &mut buf[..];
        w.put_i8(self.min_ev);
        w.put_i8(self.max_ev);
        w.put_u16(self.max_zoom_x100);
        w.put_u8(self.active_lens.into());
        w.put_u8(self.battery_pct);
        w.put_u8(self.temp_celsius);
        put_frame(dst, PacketType::Telemetry, timestamp_us, &buf, &[])
    }

    pub fn decode(p: &[u8]) -> Result<Self, ProtoError> {
        let Ok(b) = <&[u8; Self::ENCODED_LEN]>::try_from(p) else {
            return Err(ProtoError::InvalidLength {
                expected: Self::ENCODED_LEN,
                got: p.len(),
            });
        };
        let t = Self {
            min_ev: i8::from_be_bytes([b[0]]),
            max_ev: i8::from_be_bytes([b[1]]),
            max_zoom_x100: u16::from_be_bytes([b[2], b[3]]),
            active_lens: CameraLens::try_from(b[4])?,
            battery_pct: b[5],
            temp_celsius: b[6],
        };
        t.validate()?;
        Ok(t)
    }
}

/// Encodes a Ping (or Pong echo). Payload is opaque to the protocol.
pub fn encode_ping(
    timestamp_us: u32,
    payload: &[u8],
    dst: &mut BytesMut,
) -> Result<(), ProtoError> {
    put_frame(dst, PacketType::Ping, timestamp_us, &[], payload)
}

/// Typed, borrowed view of one decoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packet<'a> {
    Video(VideoPayload<'a>),
    Audio(AudioPayload<'a>),
    Command(Command),
    Telemetry(Telemetry),
    Ping(&'a [u8]),
}

impl<'a> Packet<'a> {
    /// `payload` must be exactly the bytes framed by `header` (see [`crate::decode_frame`]).
    pub fn parse(header: &PacketHeader, payload: &'a [u8]) -> Result<Self, ProtoError> {
        if payload.len() != header.payload_len() {
            return Err(ProtoError::InvalidLength {
                expected: header.payload_len(),
                got: payload.len(),
            });
        }
        Ok(match header.packet_type() {
            PacketType::Video => Self::Video(VideoPayload::decode(payload)?),
            PacketType::Audio => Self::Audio(AudioPayload::decode(payload)?),
            PacketType::Command => Self::Command(Command::decode(payload)?),
            PacketType::Telemetry => Self::Telemetry(Telemetry::decode(payload)?),
            PacketType::Ping => Self::Ping(payload),
        })
    }
}

fn bool_from(field: &'static str, v: u8) -> Result<bool, ProtoError> {
    match v {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(ProtoError::InvalidField {
            field,
            value: v.into(),
        }),
    }
}

fn nonzero(field: &'static str, v: u16) -> Result<(), ProtoError> {
    in_range(field, v, 1, u16::MAX)
}

fn in_range(field: &'static str, v: u16, min: u16, max: u16) -> Result<(), ProtoError> {
    if (min..=max).contains(&v) {
        Ok(())
    } else {
        Err(ProtoError::InvalidField {
            field,
            value: v.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode_frame;

    /// Encodes via `enc`, frames back through `decode_frame`, and parses.
    fn roundtrip(enc: impl FnOnce(&mut BytesMut)) -> (PacketHeader, Vec<u8>) {
        let mut buf = BytesMut::new();
        enc(&mut buf);
        let (h, p) = decode_frame(&mut buf).unwrap().unwrap();
        assert!(buf.is_empty());
        (h, p.to_vec())
    }

    #[test]
    fn video_roundtrip() {
        let nal = [0, 0, 0, 1, 0x67, 0x42];
        let v = VideoPayload {
            kind: VideoFrameKind::Config,
            data: &nal,
        };
        let (h, p) = roundtrip(|b| v.encode(42, b).unwrap());
        assert_eq!((h.packet_type(), h.timestamp_us()), (PacketType::Video, 42));
        assert_eq!(p[0], 0x02);
        assert_eq!(Packet::parse(&h, &p), Ok(Packet::Video(v)));
    }

    #[test]
    fn audio_roundtrip() {
        let a = AudioPayload {
            duration: FrameDuration::Ms10,
            opus: &[0xF8, 0xFF, 0xFE],
        };
        let (h, p) = roundtrip(|b| a.encode(u32::MAX, b).unwrap());
        assert_eq!(p, [10, 0xF8, 0xFF, 0xFE]);
        assert_eq!(Packet::parse(&h, &p), Ok(Packet::Audio(a)));
    }

    #[test]
    fn empty_media_payload_rejected() {
        assert_eq!(
            VideoPayload::decode(&[]),
            Err(ProtoError::Truncated { needed: 1, got: 0 })
        );
        assert_eq!(
            AudioPayload::decode(&[]),
            Err(ProtoError::Truncated { needed: 1, got: 0 })
        );
        assert!(AudioPayload::decode(&[15, 1]).is_err());
        assert!(VideoPayload::decode(&[3, 1]).is_err());
    }

    #[test]
    fn command_wire_bytes_match_prd() {
        let cases: [(Command, &[u8]); 8] = [
            (Command::SetStreamMode(StreamMode::MicOnly), &[0x01, 2]),
            (Command::SwitchCamera(CameraLens::Front), &[0x02, 1]),
            (
                Command::SetVideoConfig {
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    bitrate_kbps: 8000,
                },
                &[0x03, 0x07, 0x80, 0x04, 0x38, 60, 0x1F, 0x40],
            ),
            (
                Command::SetExposureMode {
                    is_manual: true,
                    ev_step: -12,
                },
                &[0x04, 1, 0xF4],
            ),
            (
                Command::SetFocus {
                    mode: FocusMode::TouchTrigger,
                    norm_x: 10_000,
                    norm_y: 0,
                },
                &[0x05, 1, 0x27, 0x10, 0, 0],
            ),
            (
                Command::SetWhiteBalance {
                    is_manual: false,
                    kelvin: 5600,
                },
                &[0x06, 0, 0x15, 0xE0],
            ),
            (
                Command::SetZoom {
                    zoom_ratio_x100: 400,
                },
                &[0x07, 0x01, 0x90],
            ),
            (Command::SetMicSource(MicSource::BottomMainMic), &[0x08, 1]),
        ];
        for (cmd, wire) in cases {
            let (h, p) = roundtrip(|b| cmd.encode(7, b).unwrap());
            assert_eq!(h.packet_type(), PacketType::Command);
            assert_eq!(p, wire, "{cmd:?}");
            assert_eq!(Packet::parse(&h, &p), Ok(Packet::Command(cmd)));
        }
    }

    #[test]
    fn command_rejects_bad_input() {
        assert_eq!(
            Command::decode(&[]),
            Err(ProtoError::Truncated { needed: 1, got: 0 })
        );
        assert!(Command::decode(&[0x09, 0]).is_err());
        assert_eq!(
            Command::decode(&[0x01, 1, 0]),
            Err(ProtoError::InvalidLength {
                expected: 2,
                got: 3
            })
        );
        assert_eq!(
            Command::decode(&[0x03, 0, 0]),
            Err(ProtoError::InvalidLength {
                expected: 8,
                got: 3
            })
        );
        assert!(Command::decode(&[0x01, 4]).is_err());
        assert!(Command::decode(&[0x04, 2, 0]).is_err());
        assert!(Command::decode(&[0x05, 3, 0, 0, 0, 0]).is_err());
        assert!(Command::decode(&[0x05, 0, 0x27, 0x11, 0, 0]).is_err());
        assert!(Command::decode(&[0x06, 1, 0x0A, 0xEF]).is_err()); // 2799 K
        assert!(Command::decode(&[0x07, 0, 99]).is_err());
        assert!(Command::decode(&[0x03, 0, 0, 0x04, 0x38, 60, 0x1F, 0x40]).is_err());

        let mut buf = BytesMut::new();
        assert!(
            Command::SetZoom {
                zoom_ratio_x100: 401
            }
            .encode(0, &mut buf)
            .is_err()
        );
        assert!(
            Command::SetWhiteBalance {
                is_manual: true,
                kelvin: 7501
            }
            .encode(0, &mut buf)
            .is_err()
        );
        assert!(buf.is_empty(), "failed encode must not write");
    }

    #[test]
    fn telemetry_roundtrip_and_validation() {
        let t = Telemetry {
            min_ev: -12,
            max_ev: 12,
            max_zoom_x100: 800,
            active_lens: CameraLens::BackMain,
            battery_pct: 87,
            temp_celsius: 38,
        };
        let (h, p) = roundtrip(|b| t.encode(1, b).unwrap());
        assert_eq!(p, [0xF4, 12, 0x03, 0x20, 0, 87, 38]);
        assert_eq!(Packet::parse(&h, &p), Ok(Packet::Telemetry(t)));

        assert_eq!(
            Telemetry::decode(&p[..6]),
            Err(ProtoError::InvalidLength {
                expected: 7,
                got: 6
            })
        );
        assert!(Telemetry::decode(&[0xF4, 12, 0x03, 0x20, 0, 101, 38]).is_err());
        assert!(Telemetry::decode(&[12, 0xF4, 0x03, 0x20, 0, 50, 38]).is_err());
        assert!(Telemetry::decode(&[0, 0, 0, 99, 0, 50, 38]).is_err());
        assert!(Telemetry::decode(&[0, 0, 0x01, 0x90, 2, 50, 38]).is_err());
    }

    #[test]
    fn ping_roundtrip() {
        let (h, p) = roundtrip(|b| encode_ping(5, b"seq1", b).unwrap());
        assert_eq!(Packet::parse(&h, &p), Ok(Packet::Ping(b"seq1")));
    }

    #[test]
    fn parse_rejects_mismatched_payload_len() {
        let h = PacketHeader::new(PacketType::Ping, 0, 4).unwrap();
        assert_eq!(
            Packet::parse(&h, b"abc"),
            Err(ProtoError::InvalidLength {
                expected: 4,
                got: 3
            })
        );
    }
}
