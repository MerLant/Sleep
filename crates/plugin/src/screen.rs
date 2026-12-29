//! Screen capture: its C interface, and the adapter from [`Screen`] to it. A plugin calls [`export_screen!`](crate::export_screen).

use std::any::Any;
use std::ffi::{CStr, CString, c_char, c_void};

use crate::export::{Gate, Running, code, guard};
use crate::raw::ABI_VERSION;

pub const ENTRY: &str = "sleep_plugin_screen";
pub type Entry = unsafe extern "C" fn() -> *const RawScreen;

/// The data of the frame are `height` rows of `stride` bytes: 8-bit B, G, R, A.
pub const BGRA: u32 = 0;
/// macOS: the data of the frame is a CVPixelBufferRef; `stride` is unused. Whoever
/// retains it may read it even after the frame is released. Nothing is copied or
/// converted if it is NV12 (420v) with the BT.601 matrix, and already fits the
/// limits of the request.
pub const PIXEL_BUFFER: u32 = 1;

/// A picture, and the duty to release it.
#[repr(C)]
pub struct Frame {
    /// BGRA or a pixel buffer.
    pub kind: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// Must not change until it is released.
    pub data: *const c_void,
    pub owner: *mut c_void,
    /// Called with `owner` once, from any thread, by whoever is done with `data`.
    /// The client may keep a frame for as long as the screen is still.
    pub release: Option<unsafe extern "C" fn(owner: *mut c_void)>,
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
    /// The fields must be as described above.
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
    /// The picture should fit into these, keep its proportions, and have even
    /// sides.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    /// The kinds of frames the client takes, best first. Use the first one you
    /// can deliver, for the whole capture; if there is none, fail. Frames of any
    /// other kind are dropped.
    pub format_count: u32,
    pub formats: *const u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RawEvents {
    /// Pass it back.
    pub context: *mut c_void,
    /// Hands a frame over, from any thread. Returns quickly. Do not repeat a
    /// picture that has not changed.
    pub frame: unsafe extern "C" fn(context: *mut c_void, frame: *const Frame),
    /// Capture ended by itself, say because the window was closed.
    pub ended: unsafe extern "C" fn(context: *mut c_void, reason: *const c_char),
}

/// Adds something that can be shown to a list. `id` is what `start` gets.
pub type Add = unsafe extern "C" fn(context: *mut c_void, id: *const c_char, title: *const c_char);

/// What `sleep_plugin_screen()` returns. The plugin only delivers pictures; the
/// client has them encoded, and sends them.
#[repr(C)]
pub struct RawScreen {
    pub abi_version: u32,
    /// Calls `add` for everything that can be shown, screens first. Returns 0, or
    /// anything else with a message in `error`. Runs on any thread, may be slow
    /// and may ask the user for permission.
    pub list: Option<unsafe extern "C" fn(add: Add, context: *mut c_void, error: *mut c_char, error_size: u32) -> i32>,
    /// Starts a capture, or returns null with a message in `error`. `request` and
    /// `events` are valid during the call: copy them. Several captures may exist
    /// at once.
    pub start: Option<
        unsafe extern "C" fn(
            id: *const c_char,
            request: *const RawRequest,
            events: *const RawEvents,
            error: *mut c_char,
            error_size: u32,
        ) -> *mut c_void,
    >,
    /// Must not return while an event is being sent, nor send any afterwards.
    pub stop: Option<unsafe extern "C" fn(capture: *mut c_void)>,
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
pub struct Sink(Gate<RawEvents>);

impl Sink {
    pub fn frame(&self, frame: Frame) {
        // SAFETY: the client's function, valid until the gate is closed. The
        // client takes the frame over.
        self.0.call(|e| unsafe { (e.frame)(e.context, &raw const *std::mem::ManuallyDrop::new(frame)) });
    }

    /// Capture ended by itself.
    pub fn ended(&self, reason: &str) {
        let reason = CString::new(reason.replace('\0', "")).unwrap_or_default();
        // SAFETY: as above.
        self.0.call(|e| unsafe { (e.ended)(e.context, reason.as_ptr()) });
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

type RunningCapture = Running<dyn Any + Send, RawEvents>;

unsafe extern "C" fn list<T: Describe>(add: Add, context: *mut c_void, error: *mut c_char, size: u32) -> i32 {
    // SAFETY: the client's buffer, and its function during its call.
    unsafe {
        let sources = guard(error, size, || (T::SCREEN.sources)());
        code(sources.map(|sources| {
            for source in sources {
                if let (Ok(id), Ok(title)) = (CString::new(source.id), CString::new(source.title)) {
                    add(context, id.as_ptr(), title.as_ptr());
                }
            }
        }))
    }
}

unsafe extern "C" fn start<T: Describe>(
    source: *const c_char,
    request: *const RawRequest,
    events: *const RawEvents,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    // SAFETY: the client's arguments, valid during the call.
    unsafe {
        let RawRequest { max_width, max_height, fps, format_count, formats } = request.read();
        let formats =
            if formats.is_null() { &[] } else { std::slice::from_raw_parts(formats, format_count as usize) }.to_vec();
        let source = CStr::from_ptr(source).to_string_lossy().into_owned();
        let request = Request { source, max_width, max_height, fps, formats };
        let gate = Gate::new(events.read());
        let sink = Sink(gate.clone());
        RunningCapture::open(gate, error, size, || (T::SCREEN.start)(request, sink))
    }
}

unsafe extern "C" fn stop(capture: *mut c_void) {
    // SAFETY: comes from `start` and is not used again.
    unsafe { RunningCapture::close(capture) }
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
