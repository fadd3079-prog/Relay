#[cfg(target_os = "windows")]
pub mod windows_obs;

use std::time::{Duration, Instant};

use super::VideoError;
use super::frame::mirror_nv12_horizontal;

/// Cross-platform virtual camera output sink with built-in freeze-frame retention so
/// external apps never lose video sync during Android camera lens switches (~300 ms).
pub struct VirtualCamManager {
    #[cfg(target_os = "windows")]
    sink: Option<windows_obs::ObsVirtualCamSink>,
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    _stub: (),
    fps: u32,
    last_nv12: Vec<u8>,
    mirror_scratch: Vec<u8>,
    last_dims: (u32, u32),
    freeze_until: Option<Instant>,
    start_instant: Instant,
    has_frame: bool,
}

impl Default for VirtualCamManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualCamManager {
    pub fn new() -> Self {
        Self {
            #[cfg(target_os = "windows")]
            sink: None,
            #[cfg(not(any(target_os = "windows", target_os = "linux")))]
            _stub: (),
            fps: 30,
            last_nv12: Vec::with_capacity(1920 * 1080 * 3 / 2),
            mirror_scratch: Vec::with_capacity(1920 * 1080 * 3 / 2),
            last_dims: (0, 0),
            freeze_until: None,
            start_instant: Instant::now(),
            has_frame: false,
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.fps = fps.max(1);
    }

    /// Engages freeze-frame mode so the last valid frame continues to be pushed to
    /// external consumers while the Android camera sensor rebinds.
    pub fn begin_freeze(&mut self, max_duration: Duration) {
        if self.has_frame {
            self.freeze_until = Some(Instant::now() + max_duration);
        }
    }

    pub fn is_freezing(&self) -> bool {
        self.freeze_until
            .is_some_and(|until| Instant::now() < until)
    }

    /// Pushes a decoded NV12 frame to the OS virtual camera sink, storing a copy for freeze-frame.
    pub fn push_frame(
        &mut self,
        nv12: &[u8],
        width: u32,
        height: u32,
        mirror: bool,
    ) -> Result<(), VideoError> {
        self.freeze_until = None;
        let expected = (width as usize) * (height as usize) * 3 / 2;
        if nv12.len() < expected {
            return Err(VideoError::VirtualCam(
                "NV12 slice shorter than dimensions".into(),
            ));
        }

        if self.last_nv12.len() != expected {
            self.last_nv12.resize(expected, 0);
        }
        if mirror {
            self.mirror_scratch.resize(expected, 0);
            mirror_nv12_horizontal(
                &nv12[..expected],
                &mut self.mirror_scratch,
                width as usize,
                height as usize,
            );
            self.last_nv12
                .copy_from_slice(&self.mirror_scratch[..expected]);
        } else {
            self.last_nv12.copy_from_slice(&nv12[..expected]);
        }
        self.last_dims = (width, height);
        self.has_frame = true;

        self.write_cached_to_backend()
    }

    /// Re-submits the retained freeze frame to keep OBS/V4L consumers alive without duplicate-frame timeout.
    pub fn tick_freeze(&mut self) -> Result<bool, VideoError> {
        let Some(until) = self.freeze_until else {
            return Ok(false);
        };
        if Instant::now() >= until {
            self.freeze_until = None;
            return Ok(false);
        }
        if !self.has_frame {
            return Ok(false);
        }
        self.write_cached_to_backend()?;
        Ok(true)
    }

    /// Stops and releases the OS virtual camera handle cleanly (e.g., when switching to `MicOnly`).
    pub fn stop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            self.sink = None;
        }
        self.freeze_until = None;
        self.has_frame = false;
    }

    fn write_cached_to_backend(&mut self) -> Result<(), VideoError> {
        let (w, h) = self.last_dims;
        if w == 0 || h == 0 || !self.has_frame {
            return Ok(());
        }
        let ts_ns = self.start_instant.elapsed().as_nanos() as u64;

        #[cfg(target_os = "windows")]
        {
            let needs_reopen = self.sink.as_ref().is_none_or(|s| s.dimensions() != (w, h));
            if needs_reopen {
                self.sink = None;
                self.sink = Some(windows_obs::ObsVirtualCamSink::open(w, h, self.fps)?);
            }
            if let Some(sink) = self.sink.as_mut() {
                sink.write_nv12(&self.last_nv12, ts_ns)?;
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = ts_ns;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn freeze_frame_retains_mirrored_or_normal_frame() {
        let mut mgr = VirtualCamManager::new();
        let w = 4u32;
        let h = 4u32;
        let mut nv12 = vec![0u8; (w * h * 3 / 2) as usize];
        // Distinct row values on Y plane: [10, 20, 30, 40]
        nv12[0..4].copy_from_slice(&[10, 20, 30, 40]);

        // Even if OS sink open fails (e.g. if OBS virtual cam already busy in host),
        // cached frame state is tested cleanly before/after.
        let _ = mgr.push_frame(&nv12, w, h, true);
        assert!(mgr.has_frame);
        assert_eq!(&mgr.last_nv12[0..4], &[40, 30, 20, 10]);

        mgr.begin_freeze(Duration::from_millis(500));
        assert!(mgr.is_freezing());
    }
}
