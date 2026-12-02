/// Reusable decoded frame buffers (NV12 for virtual cam + RGBA8 for preview).
#[derive(Default)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub timestamp_us: u32,
    pub generation: u64,
    pub nv12: Vec<u8>,
    pub rgba: Vec<u8>,
}

impl VideoFrame {
    pub fn with_capacity_1080p() -> Self {
        Self {
            width: 0,
            height: 0,
            timestamp_us: 0,
            generation: 0,
            nv12: Vec::with_capacity(1920 * 1080 * 3 / 2),
            rgba: Vec::with_capacity(1920 * 1080 * 4),
        }
    }

    /// Ensures internal backing slices fit `width x height` without dropping capacity on reuse.
    pub fn resize_planes(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
        let w = width as usize;
        let h = height as usize;
        let nv12_len = w * h * 3 / 2;
        let rgba_len = w * h * 4;
        if self.nv12.len() != nv12_len {
            self.nv12.resize(nv12_len, 0);
        }
        if self.rgba.len() != rgba_len {
            self.rgba.resize(rgba_len, 0);
        }
    }
}

/// Converts planar I420 (Y + U + V) to tightly packed NV12 (Y + interleaved UV).
pub fn i420_to_nv12(
    y: &[u8],
    u: &[u8],
    v: &[u8],
    strides: (usize, usize, usize),
    width: usize,
    height: usize,
    dst_nv12: &mut [u8],
) {
    let y_size = width * height;
    debug_assert!(dst_nv12.len() >= y_size * 3 / 2);

    let (dst_y, dst_uv) = dst_nv12.split_at_mut(y_size);
    for row in 0..height {
        let src_off = row * strides.0;
        let dst_off = row * width;
        dst_y[dst_off..dst_off + width].copy_from_slice(&y[src_off..src_off + width]);
    }

    let uv_h = height / 2;
    let uv_w = width / 2;
    for row in 0..uv_h {
        let u_row = &u[row * strides.1..row * strides.1 + uv_w];
        let v_row = &v[row * strides.2..row * strides.2 + uv_w];
        let dst_row = &mut dst_uv[row * width..row * width + width];
        for col in 0..uv_w {
            dst_row[col * 2] = u_row[col];
            dst_row[col * 2 + 1] = v_row[col];
        }
    }
}

/// Copies potentially strided/padded NV12 plane into tightly packed `dst_nv12` (`w * h * 3 / 2`).
pub fn copy_strided_nv12(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
    dst_nv12: &mut [u8],
) {
    let y_size = width * height;
    debug_assert!(dst_nv12.len() >= y_size * 3 / 2);
    let (dst_y, dst_uv) = dst_nv12.split_at_mut(y_size);

    for row in 0..height {
        let src_off = row * y_stride;
        let dst_off = row * width;
        dst_y[dst_off..dst_off + width].copy_from_slice(&y_plane[src_off..src_off + width]);
    }
    let uv_h = height / 2;
    for row in 0..uv_h {
        let src_off = row * uv_stride;
        let dst_off = row * width;
        dst_uv[dst_off..dst_off + width].copy_from_slice(&uv_plane[src_off..src_off + width]);
    }
}

/// Converts tightly packed NV12 to RGBA8 using BT.601 studio-swing fixed-point math.
pub fn nv12_to_rgba(nv12: &[u8], width: usize, height: usize, dst_rgba: &mut [u8]) {
    let y_size = width * height;
    debug_assert!(nv12.len() >= y_size * 3 / 2);
    debug_assert!(dst_rgba.len() >= y_size * 4);

    let (y_plane, uv_plane) = nv12.split_at(y_size);
    for row in 0..height {
        let y_row = &y_plane[row * width..row * width + width];
        let uv_row = &uv_plane[(row / 2) * width..(row / 2) * width + width];
        let rgba_row = &mut dst_rgba[row * width * 4..(row + 1) * width * 4];

        for pair in 0..(width / 2) {
            let u = i32::from(uv_row[pair * 2]) - 128;
            let v = i32::from(uv_row[pair * 2 + 1]) - 128;
            let r_delta = 409 * v + 128;
            let g_delta = -100 * u - 208 * v + 128;
            let b_delta = 516 * u + 128;

            for px in 0..2 {
                let x = pair * 2 + px;
                let c = 298 * (i32::from(y_row[x]) - 16);
                let out = &mut rgba_row[x * 4..x * 4 + 4];
                out[0] = clamp_u8((c + r_delta) >> 8);
                out[1] = clamp_u8((c + g_delta) >> 8);
                out[2] = clamp_u8((c + b_delta) >> 8);
                out[3] = 255;
            }
        }
    }
}

/// Horizontally flips tightly packed NV12 `src` into `dst` without allocations.
pub fn mirror_nv12_horizontal(src: &[u8], dst: &mut [u8], width: usize, height: usize) {
    let y_size = width * height;
    debug_assert!(src.len() >= y_size * 3 / 2 && dst.len() >= y_size * 3 / 2);

    let (src_y, src_uv) = src.split_at(y_size);
    let (dst_y, dst_uv) = dst.split_at_mut(y_size);

    for row in 0..height {
        let s = &src_y[row * width..row * width + width];
        let d = &mut dst_y[row * width..row * width + width];
        for x in 0..width {
            d[x] = s[width - 1 - x];
        }
    }

    let uv_h = height / 2;
    let uv_pairs = width / 2;
    for row in 0..uv_h {
        let s = &src_uv[row * width..row * width + width];
        let d = &mut dst_uv[row * width..row * width + width];
        for p in 0..uv_pairs {
            let src_p = uv_pairs - 1 - p;
            d[p * 2] = s[src_p * 2];
            d[p * 2 + 1] = s[src_p * 2 + 1];
        }
    }
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}
