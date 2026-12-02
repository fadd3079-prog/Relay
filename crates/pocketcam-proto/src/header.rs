use bytes::{Buf, Bytes, BytesMut};

use crate::{PacketType, ProtoError};

pub const MAGIC: [u8; 2] = *b"PC";
pub const PROTOCOL_VERSION: u8 = 0x01;
pub const HEADER_LEN: usize = 12;
pub const MAX_PAYLOAD_LEN: usize = 16_777_216;

/// Fixed 12-byte big-endian packet header (PRD §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    packet_type: PacketType,
    timestamp_us: u32,
    payload_len: u32,
}

impl PacketHeader {
    pub fn new(
        packet_type: PacketType,
        timestamp_us: u32,
        payload_len: usize,
    ) -> Result<Self, ProtoError> {
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(ProtoError::PayloadTooLarge(payload_len));
        }
        // Lossless: MAX_PAYLOAD_LEN < u32::MAX.
        Ok(Self {
            packet_type,
            timestamp_us,
            payload_len: payload_len as u32,
        })
    }

    pub const fn packet_type(&self) -> PacketType {
        self.packet_type
    }

    /// Monotonic microseconds; wraps every ~71.6 min, compare with `wrapping_sub`.
    pub const fn timestamp_us(&self) -> u32 {
        self.timestamp_us
    }

    pub const fn payload_len(&self) -> usize {
        self.payload_len as usize
    }

    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..2].copy_from_slice(&MAGIC);
        b[2] = PROTOCOL_VERSION;
        b[3] = self.packet_type.into();
        b[4..8].copy_from_slice(&self.timestamp_us.to_be_bytes());
        b[8..12].copy_from_slice(&self.payload_len.to_be_bytes());
        b
    }

    /// Parses and validates the first 12 bytes of `src`.
    pub fn decode(src: &[u8]) -> Result<Self, ProtoError> {
        let Some(b) = src.first_chunk::<HEADER_LEN>() else {
            return Err(ProtoError::Truncated {
                needed: HEADER_LEN,
                got: src.len(),
            });
        };
        let magic = [b[0], b[1]];
        if magic != MAGIC {
            return Err(ProtoError::BadMagic(magic));
        }
        if b[2] != PROTOCOL_VERSION {
            return Err(ProtoError::UnsupportedVersion(b[2]));
        }
        let packet_type = PacketType::try_from(b[3])?;
        let timestamp_us = u32::from_be_bytes([b[4], b[5], b[6], b[7]]);
        let payload_len = u32::from_be_bytes([b[8], b[9], b[10], b[11]]);
        Self::new(packet_type, timestamp_us, payload_len as usize)
    }
}

/// Appends header + `prefix` + `body` to `dst`. Writes nothing on error.
/// Allocation-free when `dst` has spare capacity (pre-allocate at session start).
pub(crate) fn put_frame(
    dst: &mut BytesMut,
    packet_type: PacketType,
    timestamp_us: u32,
    prefix: &[u8],
    body: &[u8],
) -> Result<(), ProtoError> {
    let payload_len = prefix.len() + body.len();
    let header = PacketHeader::new(packet_type, timestamp_us, payload_len)?;
    dst.reserve(HEADER_LEN + payload_len);
    dst.extend_from_slice(&header.to_bytes());
    dst.extend_from_slice(prefix);
    dst.extend_from_slice(body);
    Ok(())
}

/// Splits one complete frame off the front of a stream read buffer.
///
/// Returns `Ok(None)` when more bytes are needed. The header is validated as soon as
/// 12 bytes are buffered so garbage is rejected without waiting for a bogus payload.
/// The returned payload shares the buffer's allocation (no copy).
pub fn decode_frame(src: &mut BytesMut) -> Result<Option<(PacketHeader, Bytes)>, ProtoError> {
    if src.len() < HEADER_LEN {
        return Ok(None);
    }
    let header = PacketHeader::decode(src)?;
    let frame_len = HEADER_LEN + header.payload_len();
    if src.len() < frame_len {
        src.reserve(frame_len - src.len());
        return Ok(None);
    }
    src.advance(HEADER_LEN);
    Ok(Some((header, src.split_to(header.payload_len()).freeze())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout_is_big_endian() {
        let h = PacketHeader::new(PacketType::Audio, 0x0102_0304, 0x000A_0B0C).unwrap();
        assert_eq!(
            h.to_bytes(),
            [
                0x50, 0x43, 0x01, 0x02, 0x01, 0x02, 0x03, 0x04, 0x00, 0x0A, 0x0B, 0x0C
            ]
        );
        assert_eq!(PacketHeader::decode(&h.to_bytes()), Ok(h));
    }

    #[test]
    fn header_rejects_invalid_input() {
        let good = PacketHeader::new(PacketType::Video, 7, 3)
            .unwrap()
            .to_bytes();

        assert_eq!(
            PacketHeader::decode(&good[..11]),
            Err(ProtoError::Truncated {
                needed: 12,
                got: 11
            })
        );

        let mut b = good;
        b[0] = b'X';
        assert_eq!(PacketHeader::decode(&b), Err(ProtoError::BadMagic(*b"XC")));

        let mut b = good;
        b[2] = 2;
        assert_eq!(
            PacketHeader::decode(&b),
            Err(ProtoError::UnsupportedVersion(2))
        );

        let mut b = good;
        b[3] = 0;
        assert!(matches!(
            PacketHeader::decode(&b),
            Err(ProtoError::InvalidField { .. })
        ));

        let mut b = good;
        b[8..12].copy_from_slice(&(MAX_PAYLOAD_LEN as u32 + 1).to_be_bytes());
        assert_eq!(
            PacketHeader::decode(&b),
            Err(ProtoError::PayloadTooLarge(MAX_PAYLOAD_LEN + 1))
        );
    }

    #[test]
    fn max_payload_is_inclusive() {
        assert!(PacketHeader::new(PacketType::Video, 0, MAX_PAYLOAD_LEN).is_ok());
        assert_eq!(
            PacketHeader::new(PacketType::Video, 0, MAX_PAYLOAD_LEN + 1),
            Err(ProtoError::PayloadTooLarge(MAX_PAYLOAD_LEN + 1))
        );
    }

    fn frame(ty: PacketType, ts: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = PacketHeader::new(ty, ts, payload.len())
            .unwrap()
            .to_bytes()
            .to_vec();
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn decode_frame_handles_byte_by_byte_stream() {
        let wire = [
            frame(PacketType::Ping, 1, b"abc"),
            frame(PacketType::Audio, 2, b""),
        ]
        .concat();
        let mut buf = BytesMut::new();
        let mut out = Vec::new();
        for &byte in &wire {
            buf.extend_from_slice(&[byte]);
            while let Some((h, p)) = decode_frame(&mut buf).unwrap() {
                out.push((h.packet_type(), h.timestamp_us(), p));
            }
        }
        assert_eq!(
            out,
            [
                (PacketType::Ping, 1, Bytes::from_static(b"abc")),
                (PacketType::Audio, 2, Bytes::new())
            ]
        );
        assert!(buf.is_empty());
    }

    #[test]
    fn decode_frame_leaves_trailing_bytes() {
        let mut buf = BytesMut::from(&[frame(PacketType::Ping, 9, b"xy"), vec![0x50]].concat()[..]);
        let (h, p) = decode_frame(&mut buf).unwrap().unwrap();
        assert_eq!((h.timestamp_us(), &p[..]), (9, &b"xy"[..]));
        assert_eq!(&buf[..], &[0x50]);
        assert_eq!(decode_frame(&mut buf), Ok(None));
    }

    #[test]
    fn decode_frame_rejects_garbage_header_early() {
        let mut buf = BytesMut::from(&[0u8; HEADER_LEN][..]);
        assert_eq!(decode_frame(&mut buf), Err(ProtoError::BadMagic([0, 0])));
    }
}
