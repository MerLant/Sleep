use std::ffi::c_void;
use std::sync::Arc;

use sleep_plugin::screen::{self, BGRA};

use crate::VideoError;

/// A picture that was captured or decoded. Its pixels are in memory, or in a
/// form that only plugins understand. Clones share it.
#[derive(Clone)]
pub struct Frame(Arc<screen::Frame>);

impl Frame {
    /// `data` holds rows of `stride` bytes, 8-bit BGRA.
    pub fn bgra(width: u32, height: u32, stride: u32, data: Vec<u8>) -> Result<Self, VideoError> {
        if (data.len() as u64) < u64::from(stride) * u64::from(height) {
            return Err(VideoError::BadFrame("size does not match the pixel data"));
        }
        // SAFETY: just checked.
        unsafe { Self::from_raw(screen::Frame::bgra(width, height, stride, data)) }
    }

    /// Checks what can be checked of a frame that a plugin hands over.
    ///
    /// # Safety
    /// The frame must be as `sleep_screen.h` requires.
    pub unsafe fn from_raw(frame: screen::Frame) -> Result<Self, VideoError> {
        if frame.data.is_null() {
            return Err(VideoError::BadFrame("no data"));
        }
        // What the rows of another kind are is between the two plugins.
        let short = frame.kind == BGRA && u64::from(frame.stride) < u64::from(frame.width) * 4;
        if frame.width == 0 || frame.height == 0 || short {
            return Err(VideoError::BadFrame("impossible size"));
        }
        Ok(Self(Arc::new(frame)))
    }

    /// For a plugin, which shares the ownership.
    pub(crate) fn share(&self) -> screen::Frame {
        unsafe extern "C" fn release(owner: *mut c_void) {
            // SAFETY: the reference given away below, released once.
            drop(unsafe { Arc::from_raw(owner.cast_const().cast::<screen::Frame>()) });
        }
        let screen::Frame { kind, width, height, stride, data, .. } = *self.0;
        let owner = Arc::into_raw(self.0.clone()).cast_mut().cast();
        screen::Frame { kind, width, height, stride, data, owner, release: Some(release) }
    }

    pub fn kind(&self) -> u32 {
        self.0.kind
    }

    pub fn width(&self) -> u32 {
        self.0.width
    }

    pub fn height(&self) -> u32 {
        self.0.height
    }

    pub fn size(&self) -> (u32, u32) {
        (self.0.width, self.0.height)
    }

    /// Bytes per row of [`Frame::pixels`]; may exceed `width * 4`.
    pub fn stride(&self) -> u32 {
        self.0.stride
    }

    /// 8-bit BGRA, if it is in memory.
    pub fn pixels(&self) -> Option<&[u8]> {
        // SAFETY: whoever made it promised that.
        unsafe { self.0.pixels() }
    }

    /// A copy of the pixels without gaps between the rows.
    pub fn packed(&self) -> Option<Vec<u8>> {
        let (row, stride) = (self.0.width as usize * 4, self.0.stride as usize);
        let pixels = self.pixels()?;
        Some(if row == stride {
            pixels.to_vec()
        } else {
            pixels.chunks(stride).flat_map(|r| &r[..row]).copied().collect()
        })
    }
}
