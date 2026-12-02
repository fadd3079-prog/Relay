use std::mem::ManuallyDrop;

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_FLAG, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Media::MediaFoundation::{
    CMSH264DecoderMFT, IMF2DBuffer, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSample, IMFTransform,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SA_D3D11_AWARE, MF_VERSION, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown,
    MFStartup, MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{HRESULT, Interface};

use super::VideoError;
use super::frame::{VideoFrame, copy_strided_nv12, nv12_to_rgba};

/// Whether Media Foundation initialized with D3D11VA hardware acceleration or CPU MFT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MfAccelMode {
    D3D11Hardware,
    SoftwareMft,
}

struct ComMfGuard {
    should_uninit_com: bool,
    mf_started: bool,
}

impl ComMfGuard {
    fn init() -> Result<Self, VideoError> {
        let hr: HRESULT = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let should_uninit_com = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(VideoError::MediaFoundation(format!(
                "CoInitializeEx failed: {hr:?}"
            )));
        };

        if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
            if should_uninit_com {
                unsafe { CoUninitialize() };
            }
            return Err(VideoError::MediaFoundation(format!(
                "MFStartup failed: {err}"
            )));
        }

        Ok(Self {
            should_uninit_com,
            mf_started: true,
        })
    }
}

impl Drop for ComMfGuard {
    fn drop(&mut self) {
        if self.mf_started {
            let _ = unsafe { MFShutdown() };
        }
        if self.should_uninit_com {
            unsafe { CoUninitialize() };
        }
    }
}

struct D3D11Context {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    _manager: IMFDXGIDeviceManager,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
}

/// Windows Media Foundation H.264 decoder (D3D11VA hardware-accelerated when supported,
/// synchronous MFT otherwise) producing NV12 + RGBA8 output frames.
pub struct MfH264Decoder {
    _guard: ComMfGuard,
    mft: IMFTransform,
    d3d11: Option<D3D11Context>,
    accel: MfAccelMode,
    provides_samples: bool,
    in_sample: IMFSample,
    in_buf_cap: usize,
    out_sample: Option<IMFSample>,
    out_buf_cap: u32,
    width: u32,
    height: u32,
    stride: usize,
}

// `IMFTransform` + `ID3D11Device` (with `ID3D11Multithread`) are safe to move to the decoder task
// because `MfH264Decoder` is accessed exclusively from a single decoder thread.
unsafe impl Send for MfH264Decoder {}

impl MfH264Decoder {
    pub fn new() -> Result<Self, VideoError> {
        let guard = ComMfGuard::init()?;

        let mft: IMFTransform =
            unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| VideoError::MediaFoundation(format!("CoCreateInstance MFT: {e}")))?;

        let mut d3d11 = None;
        let mut accel = MfAccelMode::SoftwareMft;

        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
            let d3d11_aware = unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0);
            if d3d11_aware != 0
                && let Some((ctx, mgr)) = try_init_d3d11()
            {
                let ptr = mgr.as_raw() as usize;
                if unsafe { mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, ptr) }.is_ok() {
                    d3d11 = Some(ctx);
                    accel = MfAccelMode::D3D11Hardware;
                }
            }
        }

        let in_type = unsafe { MFCreateMediaType() }
            .map_err(|e| VideoError::MediaFoundation(format!("MFCreateMediaType in: {e}")))?;
        unsafe {
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| VideoError::MediaFoundation(format!("SetInputType H264: {e}")))?;
        }

        select_nv12_output(&mft)?;

        unsafe {
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
        }

        let stream_info = unsafe { mft.GetOutputStreamInfo(0) }
            .map_err(|e| VideoError::MediaFoundation(format!("GetOutputStreamInfo: {e}")))?;
        let provides_samples =
            (stream_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

        let initial_in_cap = 1_048_576;
        let in_sample = create_sample_with_buffer(initial_in_cap as u32)?;

        let mut decoder = Self {
            _guard: guard,
            mft,
            d3d11,
            accel,
            provides_samples,
            in_sample,
            in_buf_cap: initial_in_cap,
            out_sample: None,
            out_buf_cap: 0,
            width: 0,
            height: 0,
            stride: 0,
        };
        decoder.refresh_output_format()?;
        Ok(decoder)
    }

    pub fn accel_mode(&self) -> MfAccelMode {
        self.accel
    }

    pub fn reset(&mut self) -> Result<(), VideoError> {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            self.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
        }
        Ok(())
    }

    /// Feeds one Annex-B access unit (or SPS/PPS + IDR) and extracts the latest NV12/RGBA frame.
    pub fn decode(
        &mut self,
        annex_b: &[u8],
        timestamp_us: u32,
        frame: &mut VideoFrame,
    ) -> Result<bool, VideoError> {
        if annex_b.is_empty() {
            return Ok(false);
        }

        self.write_input_sample(annex_b, timestamp_us)?;

        match unsafe { self.mft.ProcessInput(0, &self.in_sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                // Drain pending output first, then retry ProcessInput.
                let _ = self.drain_output(timestamp_us, frame)?;
                unsafe { self.mft.ProcessInput(0, &self.in_sample, 0) }.map_err(|err| {
                    VideoError::MediaFoundation(format!("ProcessInput retry: {err}"))
                })?;
            }
            Err(e) => return Err(VideoError::MediaFoundation(format!("ProcessInput: {e}"))),
        }

        self.drain_output(timestamp_us, frame)
    }

    fn write_input_sample(&mut self, data: &[u8], timestamp_us: u32) -> Result<(), VideoError> {
        if data.len() > self.in_buf_cap {
            let new_cap = data.len().next_power_of_two();
            self.in_sample = create_sample_with_buffer(new_cap as u32)?;
            self.in_buf_cap = new_cap;
        }
        unsafe {
            let buf = self
                .in_sample
                .GetBufferByIndex(0)
                .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)
                .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            let _ = buf.Unlock();
            buf.SetCurrentLength(data.len() as u32)
                .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
            // 100-ns units from microseconds.
            let _ = self.in_sample.SetSampleTime(i64::from(timestamp_us) * 10);
        }
        Ok(())
    }

    fn drain_output(
        &mut self,
        timestamp_us: u32,
        frame: &mut VideoFrame,
    ) -> Result<bool, VideoError> {
        let mut produced = false;

        loop {
            let sample_for_mft = if self.provides_samples {
                None
            } else {
                self.ensure_output_sample()?;
                self.out_sample.clone()
            };

            let mut out_buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample_for_mft),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;

            let res = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut out_buf), &mut status)
            };

            // Take ownership back so ManuallyDrop never leaks COM refs.
            let returned_sample = unsafe { ManuallyDrop::take(&mut out_buf.pSample) };
            let _events = unsafe { ManuallyDrop::take(&mut out_buf.pEvents) };

            match res {
                Ok(()) => {
                    if let Some(sample) = returned_sample {
                        self.extract_sample_into_frame(&sample, timestamp_us, frame)?;
                        produced = true;
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    select_nv12_output(&self.mft)?;
                    self.refresh_output_format()?;
                    continue;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(VideoError::MediaFoundation(format!("ProcessOutput: {e}"))),
            }
        }

        Ok(produced)
    }

    fn ensure_output_sample(&mut self) -> Result<(), VideoError> {
        let info = unsafe { self.mft.GetOutputStreamInfo(0) }
            .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
        let needed = info.cbSize.max(self.width * self.height * 3 / 2).max(4096);
        if self.out_sample.is_none() || self.out_buf_cap < needed {
            self.out_sample = Some(create_sample_with_buffer(needed)?);
            self.out_buf_cap = needed;
        }
        Ok(())
    }

    fn refresh_output_format(&mut self) -> Result<(), VideoError> {
        let out_type = unsafe { self.mft.GetOutputCurrentType(0) }
            .map_err(|e| VideoError::MediaFoundation(format!("GetOutputCurrentType: {e}")))?;
        if let Ok(size_packed) = unsafe { out_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
            let w = (size_packed >> 32) as u32;
            let h = (size_packed & 0xFFFF_FFFF) as u32;
            self.width = w;
            self.height = h;
            let default_stride = unsafe { out_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
                .map(|v| (v as i32).unsigned_abs())
                .unwrap_or(w);
            self.stride = default_stride.max(w) as usize;
        }
        let info = unsafe { self.mft.GetOutputStreamInfo(0) }
            .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
        self.provides_samples = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        Ok(())
    }

    fn extract_sample_into_frame(
        &mut self,
        sample: &IMFSample,
        timestamp_us: u32,
        frame: &mut VideoFrame,
    ) -> Result<(), VideoError> {
        let w = self.width as usize;
        let h = self.height as usize;
        if w == 0 || h == 0 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
            return Err(VideoError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }

        frame.resize_planes(self.width, self.height);
        frame.timestamp_us = timestamp_us;

        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .or_else(|_| unsafe { sample.GetBufferByIndex(0) })
            .map_err(|e| VideoError::MediaFoundation(format!("GetBufferByIndex: {e}")))?;

        // Path 1: D3D11VA hardware surface (`IMFDXGIBuffer`).
        if let Ok(dxgi_buf) = buffer.cast::<IMFDXGIBuffer>()
            && let Some(d3d11) = self.d3d11.as_mut()
        {
            copy_dxgi_nv12_to_frame(d3d11, &dxgi_buf, w, h, &mut frame.nv12)?;
            nv12_to_rgba(&frame.nv12, w, h, &mut frame.rgba);
            frame.generation = frame.generation.wrapping_add(1);
            return Ok(());
        }

        // Path 2: `IMF2DBuffer` strided surface.
        if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
            let mut scanline0 = std::ptr::null_mut();
            let mut pitch = 0i32;
            unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }
                .map_err(|e| VideoError::MediaFoundation(format!("Lock2D: {e}")))?;
            let stride = pitch.unsigned_abs() as usize;
            let total_rows = h + h / 2;
            let slice = unsafe { std::slice::from_raw_parts(scanline0, stride * total_rows) };
            let (y_plane, uv_plane) = slice.split_at(stride * h);
            copy_strided_nv12(y_plane, stride, uv_plane, stride, w, h, &mut frame.nv12);
            let _ = unsafe { buf2d.Unlock2D() };
            nv12_to_rgba(&frame.nv12, w, h, &mut frame.rgba);
            frame.generation = frame.generation.wrapping_add(1);
            return Ok(());
        }

        // Path 3: Flat memory buffer.
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut cur_len)) }
            .map_err(|e| VideoError::MediaFoundation(format!("Lock buffer: {e}")))?;
        let stride = self.stride.max(w);
        let needed = stride * (h + h / 2);
        let len = (cur_len as usize).min(needed);
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        if slice.len() >= stride * (h + h / 2) {
            let (y_plane, uv_plane) = slice.split_at(stride * h);
            copy_strided_nv12(y_plane, stride, uv_plane, stride, w, h, &mut frame.nv12);
            nv12_to_rgba(&frame.nv12, w, h, &mut frame.rgba);
            frame.generation = frame.generation.wrapping_add(1);
        }
        let _ = unsafe { buffer.Unlock() };
        Ok(())
    }
}

fn copy_dxgi_nv12_to_frame(
    d3d11: &mut D3D11Context,
    dxgi_buf: &IMFDXGIBuffer,
    w: usize,
    h: usize,
    dst_nv12: &mut [u8],
) -> Result<(), VideoError> {
    let mut tex_raw: *mut core::ffi::c_void = std::ptr::null_mut();
    unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut tex_raw) }
        .map_err(|e| VideoError::MediaFoundation(format!("IMFDXGIBuffer::GetResource: {e}")))?;
    let gpu_tex = unsafe { ID3D11Texture2D::from_raw(tex_raw) };
    let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }
        .map_err(|e| VideoError::MediaFoundation(format!("GetSubresourceIndex: {e}")))?;

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { gpu_tex.GetDesc(&mut desc) };

    let recreate = d3d11
        .staging
        .as_ref()
        .is_none_or(|(_, sw, sh)| *sw != desc.Width || *sh != desc.Height);
    if recreate {
        let mut st_desc = desc;
        st_desc.Usage = D3D11_USAGE_STAGING;
        st_desc.BindFlags = D3D11_BIND_FLAG(0).0 as u32;
        st_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        st_desc.MiscFlags = 0;
        st_desc.ArraySize = 1;
        let mut staging_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11
                .device
                .CreateTexture2D(&st_desc, None, Some(&mut staging_tex))
        }
        .map_err(|e| VideoError::MediaFoundation(format!("CreateTexture2D staging: {e}")))?;
        let staging_tex = staging_tex
            .ok_or_else(|| VideoError::MediaFoundation("CreateTexture2D returned null".into()))?;
        d3d11.staging = Some((staging_tex, desc.Width, desc.Height));
    }

    let (staging_tex, _, tex_h) = d3d11
        .staging
        .as_ref()
        .ok_or_else(|| VideoError::MediaFoundation("missing staging texture".into()))?;

    let dst_res: ID3D11Resource = staging_tex
        .cast()
        .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;
    let src_res: ID3D11Resource = gpu_tex
        .cast()
        .map_err(|e| VideoError::MediaFoundation(e.to_string()))?;

    unsafe {
        d3d11
            .context
            .CopySubresourceRegion(&dst_res, 0, 0, 0, 0, &src_res, subresource, None);
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        d3d11
            .context
            .Map(&dst_res, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| VideoError::MediaFoundation(format!("Staging Map: {e}")))?;
    }

    let stride = mapped.RowPitch as usize;
    let tex_height = (*tex_h as usize).max(h);
    let total_rows = tex_height + tex_height / 2;
    let slice =
        unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), stride * total_rows) };
    let y_plane = &slice[..stride * h];
    // DXVA textures may align height to macroblock (e.g. 1080 -> 1088), so UV starts at `stride * tex_height`.
    let uv_plane = &slice[stride * tex_height..];
    copy_strided_nv12(y_plane, stride, uv_plane, stride, w, h, dst_nv12);

    unsafe { d3d11.context.Unmap(&dst_res, 0) };
    Ok(())
}

fn try_init_d3d11() -> Option<(D3D11Context, IMFDXGIDeviceManager)> {
    let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let levels = [D3D_FEATURE_LEVEL_11_0];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .ok()?;
    }

    let device = device?;
    let context = context?;

    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }

    let mut reset_token = 0u32;
    let mut manager: Option<IMFDXGIDeviceManager> = None;
    unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager).ok()? };
    let manager = manager?;
    unsafe { manager.ResetDevice(&device, reset_token).ok()? };

    let ctx = D3D11Context {
        device,
        context,
        _manager: manager.clone(),
        staging: None,
    };
    Some((ctx, manager))
}

fn select_nv12_output(mft: &IMFTransform) -> Result<(), VideoError> {
    let mut idx = 0u32;
    loop {
        let out_type = match unsafe { mft.GetOutputAvailableType(0, idx) } {
            Ok(t) => t,
            Err(_) => {
                return Err(VideoError::MediaFoundation(
                    "no NV12 output media type found".into(),
                ));
            }
        };
        if let Ok(subtype) = unsafe { out_type.GetGUID(&MF_MT_SUBTYPE) }
            && subtype == MFVideoFormat_NV12
        {
            unsafe { mft.SetOutputType(0, &out_type, 0) }
                .map_err(|e| VideoError::MediaFoundation(format!("SetOutputType NV12: {e}")))?;
            return Ok(());
        }
        idx += 1;
    }
}

fn create_sample_with_buffer(capacity: u32) -> Result<IMFSample, VideoError> {
    let sample = unsafe { MFCreateSample() }
        .map_err(|e| VideoError::MediaFoundation(format!("MFCreateSample: {e}")))?;
    let buffer = unsafe { MFCreateMemoryBuffer(capacity) }
        .map_err(|e| VideoError::MediaFoundation(format!("MFCreateMemoryBuffer: {e}")))?;
    unsafe { sample.AddBuffer(&buffer) }
        .map_err(|e| VideoError::MediaFoundation(format!("AddBuffer: {e}")))?;
    Ok(sample)
}
