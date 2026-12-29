//! Screen capture: `include/sleep_screen.h` in Rust, and the adapter from
//! [`Screen`] to it. A plugin calls [`export_screen!`](crate::export_screen).

use std::any::Any;
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, PoisonError, RwLock};

use crate::raw::{ABI_VERSION, PANIC, report};

pub const ENTRY: &str = "sleep_plugin_screen";
pub type Entry = unsafe extern "C" fn() -> *const RawScreen;

pub const BGRA: u32 = 0;
pub const PIXEL_BUFFER: u32 = 1;

/// A picture, and the duty to release it.
#[repr(C)]
pub struct Frame {
    pub kind: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub data: *const c_void,
    pub owner: *mut c_void,
    pub release: Option<unsafe extern "C" fn(*mut c_void)>,
}

// SAFETY: the interface requires that the data does not change, and that it
// can be released from any thread.
unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}

impl Frame {
    /// `data` holds rows of `stride` bytes, 8-bit BGRA.
    pub fn bgra(width: u32, height: u32, stride: u32, data: Vec<u8>) -> Self {
        unsafe extern "C" fn release(owner: *mut c_void) {
            // SAFETY: the box made below, released once.
            drop(unsafe { Box::from_raw(owner.cast::<Vec<u8>>()) });
        }
        let data = Box::new(data);
        let pixels = data.as_ptr().cast();
        let owner = Box::into_raw(data).cast();
        Self { kind: BGRA, width, height, stride, data: pixels, owner, release: Some(release) }
    }

    /// The rows of a BGRA frame, `stride` bytes each.
    ///
    /// # Safety
    /// The frame must be as `sleep_screen.h` requires.
    pub unsafe fn pixels(&self) -> Option<&[u8]> {
        let size = self.stride as usize * self.height as usize;
        // SAFETY: guaranteed by the caller.
        (self.kind == BGRA && !self.data.is_null())
            .then(|| unsafe { std::slice::from_raw_parts(self.data.cast(), size) })
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        if let Some(release) = self.release {
            // SAFETY: a frame is released once, here.
            unsafe { release(self.owner) }
        }
    }
}

#[repr(C)]
pub struct RawRequest {
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    pub format_count: u32,
    pub formats: *const u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawEvents {
    pub context: *mut c_void,
    pub frame: unsafe extern "C" fn(*mut c_void, *const Frame),
    pub ended: unsafe extern "C" fn(*mut c_void, *const c_char),
}

// SAFETY: the interface allows events from any thread.
unsafe impl Send for RawEvents {}
unsafe impl Sync for RawEvents {}

pub type Add = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char);

#[repr(C)]
pub struct RawScreen {
    pub abi_version: u32,
    pub list: Option<unsafe extern "C" fn(Add, *mut c_void, *mut c_char, u32) -> i32>,
    pub start: Option<
        unsafe extern "C" fn(*const c_char, *const RawRequest, *const RawEvents, *mut c_char, u32) -> *mut c_void,
    >,
    pub stop: Option<unsafe extern "C" fn(*mut c_void)>,
}

/// Something that can be shown: a screen or a window.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub id: String,
    pub title: String,
}

/// What the client asks for. The picture should fit into the limits, keep its
/// proportions, and have even sides.
#[derive(Debug, Clone)]
pub struct Request {
    pub source: String,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    /// The kinds of frames the client takes, best first.
    pub formats: Vec<u32>,
}

impl Request {
    /// The best format for the client among those the plugin can deliver.
    pub fn choose(&self, offered: &[u32]) -> Result<u32, String> {
        let known = self.formats.iter().copied().find(|f| offered.contains(f));
        known.ok_or_else(|| "нет общего формата кадров с кодировщиком".into())
    }
}

/// Fits `width`×`height` into the limits, keeping the aspect ratio. H.264
/// 4:2:0 needs even sizes.
pub fn fit(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let scale =
        (f64::from(max_width) / f64::from(width.max(1))).min(f64::from(max_height) / f64::from(height.max(1))).min(1.0);
    let even = |v: u32| (((f64::from(v) * scale) / 2.0).round() as u32 * 2).max(2);
    (even(width), even(height))
}

/// Takes the frames of one capture, from any thread. Silent once the capture
/// has been stopped.
#[derive(Clone)]
pub struct Sink(Arc<RwLock<Option<RawEvents>>>);

impl Sink {
    pub fn frame(&self, frame: Frame) {
        if let Some(events) = &*self.0.read().unwrap_or_else(PoisonError::into_inner) {
            // SAFETY: the client's functions, valid until `close`. The client
            // takes the frame over.
            unsafe { (events.frame)(events.context, &raw const *std::mem::ManuallyDrop::new(frame)) }
        }
    }

    /// Capture ended by itself.
    pub fn ended(&self, reason: &str) {
        let reason = CString::new(reason.replace('\0', "")).unwrap_or_default();
        if let Some(events) = &*self.0.read().unwrap_or_else(PoisonError::into_inner) {
            // SAFETY: as above.
            unsafe { (events.ended)(events.context, reason.as_ptr()) }
        }
    }

    fn close(&self) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// A capture plugin; see [`export_screen!`](crate::export_screen).
pub struct Screen {
    /// Everything that can be shown, screens first. Runs on any thread, may be
    /// slow and may ask the user for permission.
    pub sources: fn() -> Result<Vec<Source>, String>,
    /// Dropping what it returns stops the capture.
    pub start: fn(Request, Sink) -> Result<Box<dyn Any + Send>, String>,
}

/// Exports a [`Screen`](crate::screen::Screen), given as its two functions.
#[macro_export]
macro_rules! export_screen {
    ($sources:path, $start:path) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn sleep_plugin_screen() -> *const $crate::screen::RawScreen {
            struct This;
            impl $crate::screen::Describe for This {
                const SCREEN: $crate::screen::Screen = $crate::screen::Screen { sources: $sources, start: $start };
            }
            const { &$crate::screen::export::<This>() }
        }
    };
}

/// Lets the C functions, which have no argument for it, find the plugin.
pub trait Describe {
    const SCREEN: Screen;
}

pub const fn export<T: Describe>() -> RawScreen {
    RawScreen { abi_version: ABI_VERSION, list: Some(list::<T>), start: Some(start::<T>), stop: Some(stop) }
}

/// # Safety
/// `data` must be null or point to `count` values.
pub(crate) unsafe fn copy<T: Copy>(data: *const T, count: u32) -> Vec<T> {
    // SAFETY: guaranteed by the caller.
    if data.is_null() { vec![] } else { unsafe { std::slice::from_raw_parts(data, count as usize) }.to_vec() }
}

struct Running {
    capture: Option<Box<dyn Any + Send>>,
    sink: Sink,
}

unsafe extern "C" fn list<T: Describe>(add: Add, context: *mut c_void, error: *mut c_char, size: u32) -> i32 {
    match catch_unwind(|| (T::SCREEN.sources)()).unwrap_or_else(|_| Err(PANIC.into())) {
        Ok(sources) => {
            for source in sources {
                if let (Ok(id), Ok(title)) = (CString::new(source.id), CString::new(source.title)) {
                    // SAFETY: the client's function, during its call.
                    unsafe { add(context, id.as_ptr(), title.as_ptr()) }
                }
            }
            0
        }
        Err(e) => {
            // SAFETY: the client's buffer.
            unsafe { report(&e, error, size) };
            1
        }
    }
}

unsafe extern "C" fn start<T: Describe>(
    source: *const c_char,
    request: *const RawRequest,
    events: *const RawEvents,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    // SAFETY: all of them are valid during the call.
    let (source, request, formats, events) = unsafe {
        let request = &*request;
        let formats = copy(request.formats, request.format_count);
        (CStr::from_ptr(source).to_string_lossy().into_owned(), request, formats, *events)
    };
    let sink = Sink(Arc::new(RwLock::new(Some(events))));
    let request =
        Request { source, max_width: request.max_width, max_height: request.max_height, fps: request.fps, formats };
    let given = sink.clone();
    match catch_unwind(AssertUnwindSafe(|| (T::SCREEN.start)(request, given))).unwrap_or_else(|_| Err(PANIC.into())) {
        Ok(capture) => Box::into_raw(Box::new(Running { capture: Some(capture), sink })).cast(),
        Err(e) => {
            sink.close();
            // SAFETY: the client's buffer.
            unsafe { report(&e, error, size) };
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn stop(capture: *mut c_void) {
    // SAFETY: comes from `start` and is not used again.
    let mut running = unsafe { Box::from_raw(capture.cast::<Running>()) };
    // Waits for an event that is being sent; whatever comes later is dropped.
    running.sink.close();
    let _ = catch_unwind(AssertUnwindSafe(|| drop(running.capture.take())));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_client_prefers_and_the_plugin_limits() {
        let request = |formats: &[u32]| Request {
            source: String::new(),
            max_width: 2,
            max_height: 2,
            fps: 1,
            formats: formats.to_vec(),
        };
        assert_eq!(request(&[PIXEL_BUFFER, BGRA]).choose(&[BGRA, PIXEL_BUFFER]), Ok(PIXEL_BUFFER));
        assert_eq!(request(&[PIXEL_BUFFER, BGRA]).choose(&[BGRA]), Ok(BGRA));
        assert!(request(&[PIXEL_BUFFER]).choose(&[BGRA]).is_err());
    }

    #[test]
    fn fit_keeps_aspect_and_evenness() {
        assert_eq!(fit(3024, 1964, 1920, 1080), (1662, 1080));
        assert_eq!(fit(1280, 720, 1920, 1080), (1280, 720));
        assert_eq!(fit(1281, 721, 1920, 1080), (1282, 722));
    }
}
