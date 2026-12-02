use crate::ProtoError;

/// Declares a `#[repr(u8)]` wire enum with strict `TryFrom<u8>` and `From<Enum> for u8`.
macro_rules! wire_enum {
    ($(#[$meta:meta])* $name:ident { $($(#[$vmeta:meta])* $variant:ident = $value:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum $name {
            $($(#[$vmeta])* $variant = $value),+
        }

        impl TryFrom<u8> for $name {
            type Error = ProtoError;

            fn try_from(value: u8) -> Result<Self, ProtoError> {
                match value {
                    $($value => Ok(Self::$variant),)+
                    _ => Err(ProtoError::InvalidField { field: stringify!($name), value: value.into() }),
                }
            }
        }

        impl From<$name> for u8 {
            fn from(value: $name) -> u8 {
                value as u8
            }
        }
    };
}

wire_enum! {
    /// Header byte 3.
    PacketType {
        Video = 0x01,
        Audio = 0x02,
        /// Desktop -> Android.
        Command = 0x03,
        /// Android -> Desktop.
        Telemetry = 0x04,
        /// Ping and Pong share one type; the peer echoes the payload back.
        Ping = 0x05,
    }
}

wire_enum! {
    /// Video payload byte 0.
    VideoFrameKind {
        PFrame = 0x00,
        /// IDR keyframe.
        Keyframe = 0x01,
        /// SPS/PPS codec config.
        Config = 0x02,
    }
}

wire_enum! {
    /// Audio payload byte 0, in milliseconds.
    FrameDuration {
        Ms10 = 10,
        Ms20 = 20,
    }
}

wire_enum! {
    /// Command payload byte 0.
    CommandId {
        SetStreamMode = 0x01,
        SwitchCamera = 0x02,
        SetVideoConfig = 0x03,
        SetExposureMode = 0x04,
        SetFocus = 0x05,
        SetWhiteBalance = 0x06,
        SetZoom = 0x07,
        SetMicSource = 0x08,
    }
}

wire_enum! {
    StreamMode {
        Idle = 0,
        WebcamOnly = 1,
        MicOnly = 2,
        Hybrid = 3,
    }
}

impl StreamMode {
    /// Camera + video encoder may be initialised (PRD §1 rule 3).
    pub const fn uses_camera(self) -> bool {
        matches!(self, Self::WebcamOnly | Self::Hybrid)
    }

    /// Audio capture + Opus encoder may be initialised (PRD §1 rule 3).
    pub const fn uses_mic(self) -> bool {
        matches!(self, Self::MicOnly | Self::Hybrid)
    }
}

wire_enum! {
    CameraLens {
        BackMain = 0,
        Front = 1,
    }
}

wire_enum! {
    FocusMode {
        ContinuousAuto = 0,
        TouchTrigger = 1,
        LockCurrent = 2,
    }
}

wire_enum! {
    MicSource {
        Auto = 0,
        BottomMainMic = 1,
        TopSecondaryMic = 2,
    }
}

/// Desktop-side DSP chain selection (PRD §5.2.2). Never sent on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioDspMode {
    /// Gain only.
    Raw,
    /// RNNoise + gain.
    Clean,
    /// RNNoise + noise gate + soft limiter.
    Studio,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_values_match_prd() {
        assert_eq!(u8::from(PacketType::Video), 0x01);
        assert_eq!(u8::from(PacketType::Ping), 0x05);
        assert_eq!(u8::from(VideoFrameKind::Config), 0x02);
        assert_eq!(u8::from(FrameDuration::Ms20), 20);
        assert_eq!(u8::from(CommandId::SetMicSource), 0x08);
        assert_eq!(u8::from(StreamMode::Hybrid), 3);
        assert_eq!(u8::from(CameraLens::Front), 1);
        assert_eq!(u8::from(FocusMode::LockCurrent), 2);
        assert_eq!(u8::from(MicSource::TopSecondaryMic), 2);
    }

    #[test]
    fn try_from_roundtrips_and_rejects_unknown() {
        for v in 0..=u8::MAX {
            if let Ok(id) = CommandId::try_from(v) {
                assert_eq!(u8::from(id), v);
            } else {
                assert!(v == 0 || v > 0x08);
            }
        }
        assert_eq!(
            PacketType::try_from(0x06),
            Err(ProtoError::InvalidField {
                field: "PacketType",
                value: 6
            })
        );
        assert!(FrameDuration::try_from(15).is_err());
        assert!(StreamMode::try_from(4).is_err());
    }

    #[test]
    fn stream_mode_resource_isolation() {
        assert!(!StreamMode::Idle.uses_camera() && !StreamMode::Idle.uses_mic());
        assert!(StreamMode::WebcamOnly.uses_camera() && !StreamMode::WebcamOnly.uses_mic());
        assert!(!StreamMode::MicOnly.uses_camera() && StreamMode::MicOnly.uses_mic());
        assert!(StreamMode::Hybrid.uses_camera() && StreamMode::Hybrid.uses_mic());
    }
}
