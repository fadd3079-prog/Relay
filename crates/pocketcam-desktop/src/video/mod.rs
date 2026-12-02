pub mod decoder;
pub mod error;
pub mod frame;
#[cfg(target_os = "windows")]
pub mod mf_decoder;
pub mod vcam;

pub use decoder::{DecoderBackend, H264Decoder};
pub use error::VideoError;
pub use frame::{VideoFrame, i420_to_nv12, mirror_nv12_horizontal, nv12_to_rgba};
pub use vcam::VirtualCamManager;

#[cfg(test)]
mod tests {
    use openh264::encoder::Encoder;
    use openh264::formats::{RgbSliceU8, YUVBuffer};
    use pocketcam_proto::VideoFrameKind;

    use super::*;

    #[test]
    fn openh264_encodes_and_decodes_annex_b_to_nv12_and_rgba() {
        let mut enc = Encoder::new().unwrap();
        let w = 64usize;
        let h = 64usize;
        let mut rgb = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) * 3;
                rgb[idx] = 200;
                rgb[idx + 1] = 80;
                rgb[idx + 2] = 40;
            }
        }
        let yuv = YUVBuffer::from_rgb8_source(RgbSliceU8::new(&rgb, (w, h)));
        let bitstream = enc.encode(&yuv).unwrap().to_vec();

        let mut dec = H264Decoder::new_software().unwrap();
        assert_eq!(dec.backend(), DecoderBackend::OpenH264);

        let mut frame = VideoFrame::with_capacity_1080p();
        let produced = dec
            .decode_packet(VideoFrameKind::Keyframe, &bitstream, 1000, &mut frame)
            .unwrap();
        assert!(produced);
        assert_eq!((frame.width, frame.height), (w as u32, h as u32));
        assert_eq!(frame.nv12.len(), w * h * 3 / 2);
        assert_eq!(frame.rgba.len(), w * h * 4);
        assert!(
            frame.rgba[0] > frame.rgba[2],
            "red channel should exceed blue"
        );
    }

    #[test]
    fn nv12_to_rgba_and_mirror_preserve_dimensions() {
        let w = 4usize;
        let h = 2usize;
        let mut nv12 = vec![0u8; w * h * 3 / 2];
        nv12[0..w].copy_from_slice(&[16, 80, 160, 235]);
        nv12[w..w * 2].copy_from_slice(&[16, 80, 160, 235]);
        nv12[w * h..].fill(128);

        let mut mirrored = vec![0u8; nv12.len()];
        mirror_nv12_horizontal(&nv12, &mut mirrored, w, h);
        assert_eq!(&mirrored[0..4], &[235, 160, 80, 16]);

        let mut rgba = vec![0u8; w * h * 4];
        nv12_to_rgba(&nv12, w, h, &mut rgba);
        assert_eq!(rgba[0..4], [0, 0, 0, 255]);
        assert_eq!(rgba[12..16], [255, 255, 255, 255]);
    }
}
