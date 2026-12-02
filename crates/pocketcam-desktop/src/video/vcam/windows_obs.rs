use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::w;

use super::super::VideoError;

const FRAME_HEADER_SIZE: usize = 32;
const SHARED_QUEUE_TYPE_VIDEO: u32 = 0;

const SHARED_QUEUE_STATE_STARTING: u32 = 1;
const SHARED_QUEUE_STATE_READY: u32 = 2;
const SHARED_QUEUE_STATE_STOPPING: u32 = 3;

/// Exact C-ABI header layout matching OBS Studio `obs-shared-memory-queue/shared-memory-queue.c`.
#[repr(C)]
pub(crate) struct QueueHeader {
    write_idx: AtomicU32,
    read_idx: AtomicU32,
    state: AtomicU32,
    offsets: [u32; 3],
    queue_type: u32,
    cx: u32,
    cy: u32,
    _pad: u32,
    interval: u64,
    reserved: [u32; 8],
}

const _: () = assert!(std::mem::size_of::<QueueHeader>() == 80);

const fn align_32(size: usize) -> usize {
    (size + 31) & !31
}

/// Windows OBS Virtual Camera shared-memory queue writer (`L"OBSVirtualCamVideo"`).
///
/// Compatible with the standard OBS VirtualCam DirectShow filter without running OBS Studio.
pub struct ObsVirtualCamSink {
    handle: HANDLE,
    base: NonNull<u8>,
    width: u32,
    height: u32,
    interval_100ns: u64,
    frame_bytes: usize,
    offsets: [usize; 3],
}

unsafe impl Send for ObsVirtualCamSink {}

impl ObsVirtualCamSink {
    pub fn open(width: u32, height: u32, fps: u32) -> Result<Self, VideoError> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(VideoError::InvalidDimensions { width, height });
        }

        // Fail cleanly if OBS Studio or another writer already owns the shared mapping.
        if let Ok(existing) =
            unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, w!("OBSVirtualCamVideo")) }
        {
            let _ = unsafe { CloseHandle(existing) };
            return Err(VideoError::VirtualCamBusy);
        }

        let frame_bytes = (width as usize) * (height as usize) * 3 / 2;
        let mut size = align_32(std::mem::size_of::<QueueHeader>());
        let mut offsets = [0usize; 3];
        for slot in &mut offsets {
            *slot = size;
            size = align_32(size + FRAME_HEADER_SIZE + frame_bytes);
        }

        let size_u32 = u32::try_from(size)
            .map_err(|_| VideoError::VirtualCam("virtual cam mapping exceeds 4 GiB".into()))?;

        let handle = unsafe {
            CreateFileMappingW(
                HANDLE(-1isize as *mut c_void),
                None,
                PAGE_READWRITE,
                0,
                size_u32,
                w!("OBSVirtualCamVideo"),
            )
        }
        .map_err(|e| VideoError::VirtualCam(format!("CreateFileMappingW failed: {e}")))?;

        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, 0) };
        let Some(base) = NonNull::new(view.Value.cast::<u8>()) else {
            let _ = unsafe { CloseHandle(handle) };
            return Err(VideoError::VirtualCam("MapViewOfFile returned null".into()));
        };

        let interval_100ns = 10_000_000u64 / u64::from(fps.max(1));
        let header = unsafe { &*base.as_ptr().cast::<QueueHeader>() };
        unsafe {
            std::ptr::write_bytes(base.as_ptr(), 0, std::mem::size_of::<QueueHeader>());
        }
        header
            .state
            .store(SHARED_QUEUE_STATE_STARTING, Ordering::Relaxed);
        // Safety: initialized exclusively by this writer before marking READY.
        unsafe {
            let h_mut = &mut *base.as_ptr().cast::<QueueHeader>();
            h_mut.offsets = [offsets[0] as u32, offsets[1] as u32, offsets[2] as u32];
            h_mut.queue_type = SHARED_QUEUE_TYPE_VIDEO;
            h_mut.cx = width;
            h_mut.cy = height;
            h_mut.interval = interval_100ns;
        }

        Ok(Self {
            handle,
            base,
            width,
            height,
            interval_100ns,
            frame_bytes,
            offsets,
        })
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn interval_100ns(&self) -> u64 {
        self.interval_100ns
    }

    /// Writes a tightly packed NV12 frame (`width * height * 3 / 2` bytes) into the next ring slot.
    pub fn write_nv12(&mut self, nv12: &[u8], timestamp_ns: u64) -> Result<(), VideoError> {
        if nv12.len() < self.frame_bytes {
            return Err(VideoError::VirtualCam(format!(
                "NV12 buffer too small: need {}, got {}",
                self.frame_bytes,
                nv12.len()
            )));
        }

        let header = unsafe { &*self.base.as_ptr().cast::<QueueHeader>() };
        let inc = header
            .write_idx
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        let slot = (inc as usize) % 3;
        let slot_ptr = unsafe { self.base.as_ptr().add(self.offsets[slot]) };

        unsafe {
            std::ptr::write_unaligned(slot_ptr.cast::<u64>(), timestamp_ns);
            std::ptr::copy_nonoverlapping(
                nv12.as_ptr(),
                slot_ptr.add(FRAME_HEADER_SIZE),
                self.frame_bytes,
            );
        }

        header.read_idx.store(inc, Ordering::Release);
        header
            .state
            .store(SHARED_QUEUE_STATE_READY, Ordering::Release);
        Ok(())
    }
}

impl Drop for ObsVirtualCamSink {
    fn drop(&mut self) {
        let header = unsafe { &*self.base.as_ptr().cast::<QueueHeader>() };
        header
            .state
            .store(SHARED_QUEUE_STATE_STOPPING, Ordering::Release);
        let _ = unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.base.as_ptr().cast(),
            })
        };
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use super::*;

    #[test]
    fn obs_queue_header_offsets_match_c_abi() {
        assert_eq!(offset_of!(QueueHeader, write_idx), 0);
        assert_eq!(offset_of!(QueueHeader, read_idx), 4);
        assert_eq!(offset_of!(QueueHeader, state), 8);
        assert_eq!(offset_of!(QueueHeader, offsets), 12);
        assert_eq!(offset_of!(QueueHeader, queue_type), 24);
        assert_eq!(offset_of!(QueueHeader, cx), 28);
        assert_eq!(offset_of!(QueueHeader, cy), 32);
        assert_eq!(offset_of!(QueueHeader, interval), 40);
        assert_eq!(offset_of!(QueueHeader, reserved), 48);
        assert_eq!(std::mem::size_of::<QueueHeader>(), 80);
    }
}
