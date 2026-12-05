//! Full-screen movies whose container is handled by the embedding player.
use super::{MovieStreamFrame, RgbaImage};
use anyhow::{Context, Result, bail, ensure};
use std::ffi::{CString, c_char, c_void};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;

#[repr(C)]
#[derive(Default)]
pub struct MediaState {
    pub width: u32,
    pub height: u32,
    pub frame_ready: u32,
    pub ended: u32,
    pub position_ms: u64,
    pub serial: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MediaBackend {
    pub context: *mut c_void,
    pub open: unsafe extern "C" fn(*mut c_void, *const c_char, f64) -> *mut c_void,
    pub close: unsafe extern "C" fn(*mut c_void, *mut c_void),
    pub pause: unsafe extern "C" fn(*mut c_void, *mut c_void, bool),
    pub volume: unsafe extern "C" fn(*mut c_void, *mut c_void, f64),
    pub state: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut MediaState) -> bool,
    pub read: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut u8, usize, u32, u32) -> bool,
}

pub(super) struct Playback {
    backend: MediaBackend,
    handle: NonNull<c_void>,
    last_frame: Option<(u64, Arc<RgbaImage>)>,
    gain: f64,
}

impl Playback {
    pub(super) fn open(backend: MediaBackend, path: &Path, gain: f64) -> Result<Self> {
        let name = CString::new(path.to_str().context("movie path is not UTF-8")?)?;
        let handle = NonNull::new(unsafe { (backend.open)(backend.context, name.as_ptr(), gain) })
            .with_context(|| format!("opening movie {}", path.display()))?;
        Ok(Self {
            backend,
            handle,
            last_frame: None,
            gain,
        })
    }

    pub(super) fn pause(&mut self, paused: bool) {
        unsafe { (self.backend.pause)(self.backend.context, self.handle.as_ptr(), paused) };
    }

    pub(super) fn frame(&mut self, gain: f64) -> Result<HostFrame> {
        let ctx = self.backend.context;
        let handle = self.handle.as_ptr();
        if self.gain != gain {
            unsafe { (self.backend.volume)(ctx, handle, gain) };
            self.gain = gain;
        }
        let mut state = MediaState::default();
        ensure!(
            unsafe { (self.backend.state)(ctx, handle, &mut state) },
            "movie playback failed"
        );
        if state.ended != 0 {
            return Ok(HostFrame::Ended);
        }
        if state.frame_ready == 0 {
            return Ok(HostFrame::Waiting);
        }
        let changed = self.last_frame.as_ref().map(|(s, _)| *s) != Some(state.serial);
        if changed {
            let bytes = u64::from(state.width) * u64::from(state.height);
            if bytes == 0 || bytes > 64 * 1024 * 1024 {
                bail!("invalid video dimensions");
            }
            let mut rgba = vec![0; (bytes * 4) as usize];
            ensure!(
                unsafe {
                    (self.backend.read)(
                        ctx,
                        handle,
                        rgba.as_mut_ptr(),
                        rgba.len(),
                        state.width,
                        state.height,
                    )
                },
                "reading movie frame failed"
            );
            self.last_frame = Some((
                state.serial,
                Arc::new(RgbaImage {
                    width: state.width,
                    height: state.height,
                    center_x: 0,
                    center_y: 0,
                    rgba,
                }),
            ));
        }
        let frame = self.last_frame.as_ref().unwrap().1.clone();
        Ok(HostFrame::Ready(MovieStreamFrame {
            frame,
            frame_idx: state.serial as usize,
            fps: None,
            total_ms: None,
            audio: None,
            audio_ready: true,
            decoded_now: changed,
            frame_idx_is_decode_order: false,
            clamped_timer_ms: Some(state.position_ms),
        }))
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        unsafe { (self.backend.close)(self.backend.context, self.handle.as_ptr()) };
    }
}

pub(crate) enum HostFrame {
    Waiting,
    Ready(MovieStreamFrame),
    Ended,
}
