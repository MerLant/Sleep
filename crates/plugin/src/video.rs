//! Showing the user's screen and watching those of others: the C interface, and
//! the adapter from [`Video`] to it. A plugin calls
//! [`export_video!`](crate::export_video).

use std::ffi::{CStr, CString, c_char, c_void};

use crate::export::{Gate, Running, code, guard};
use crate::raw::ABI_VERSION;

pub const ENTRY: &str = "sleep_plugin_video";

#[repr(C)]
pub struct RawShareRequest {
    /// The stream should fit into these, keep the proportions of what it shows,
    /// and have even sides.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    /// Bits per second the network takes at first; see `set_bitrate`.
    pub bitrate: u32,
}

#[repr(C)]
pub struct RawPacket {
    /// On a 90 kHz clock.
    pub time: u64,
    /// 0 or 1.
    pub keyframe: u32,
    pub size: u32,
    /// Valid during the call.
    pub data: *const u8,
}

/// The functions may be called from any thread, until `stop` returns.
#[repr(C)]
pub struct RawShareEvents {
    /// Pass it back.
    pub context: *mut c_void,
    /// The stream has this size, and would use this many bits per second at most.
    /// Called before the first packet, and whenever the size changes.
    pub format: unsafe extern "C" fn(context: *mut c_void, width: u32, height: u32, bitrate: u32),
    /// Sends one access unit. Call it in the order of the stream.
    pub packet: unsafe extern "C" fn(context: *mut c_void, packet: *const RawPacket),
    /// It is over, say because the window was closed or cannot be encoded. The
    /// client still calls `stop`.
    pub ended: unsafe extern "C" fn(context: *mut c_void, reason: *const c_char),
}

/// `height` rows of `stride` bytes: 8-bit B, G, R, A.
#[repr(C)]
pub struct RawPicture {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// Valid during the call.
    pub data: *const u8,
}

/// The functions may be called from any thread, until `close` returns.
#[repr(C)]
pub struct RawWatchEvents {
    /// Pass it back.
    pub context: *mut c_void,
    /// A picture for the client to draw, if the plugin has no view.
    pub picture: unsafe extern "C" fn(context: *mut c_void, picture: *const RawPicture),
    /// The view shows pictures of this size: for the first one, and whenever the
    /// size changes.
    pub drawn: unsafe extern "C" fn(context: *mut c_void, width: u32, height: u32),
}

/// Adds something that can be shown to a list. `id` is what `share` gets.
pub type Add = unsafe extern "C" fn(context: *mut c_void, id: *const c_char, title: *const c_char);

/// What `sleep_plugin_video()` returns. A plugin can show the user's screen, or
/// let the user watch those of others, or both: it has all functions of a part, or
/// none.
///
/// The other side of a call may use another plugin, so the stream is always H.264,
/// Annex B, up to the constrained high profile: no B-frames, one reference
/// picture, parameter sets in front of every keyframe, one access unit at a time,
/// and the BT.601 matrix.
///
/// The functions of one share or viewer are never called at the same time, but
/// maybe on different threads.
#[repr(C)]
pub struct RawVideo {
    pub abi_version: u32,
    /// Sharing. Calls `add` for everything that can be shown, screens first.
    /// Returns 0, or anything else with a message in `error`. Runs on any thread,
    /// may be slow and may ask the user for permission.
    pub list: Option<unsafe extern "C" fn(add: Add, context: *mut c_void, error: *mut c_char, error_size: u32) -> i32>,
    /// Captures and encodes until it is stopped, or returns null with a message in
    /// `error`. Starts with a keyframe. `request` and `events` are valid during
    /// the call: copy them. Several may exist at once.
    ///
    /// While the picture stands still, send nothing, or a few packets that make it
    /// sharper.
    pub share: Option<
        unsafe extern "C" fn(
            id: *const c_char,
            request: *const RawShareRequest,
            events: *const RawShareEvents,
            error: *mut c_char,
            error_size: u32,
        ) -> *mut c_void,
    >,
    /// The network takes this many bits per second now. Called often; use less if
    /// the picture does not need as much.
    pub set_bitrate: Option<unsafe extern "C" fn(share: *mut c_void, bitrate: u32)>,
    /// Somebody has begun to watch, or lost a packet. Send a keyframe soon, even if
    /// the picture stands still.
    pub request_keyframe: Option<unsafe extern "C" fn(share: *mut c_void)>,
    /// Must not return while an event is being sent, nor send any afterwards.
    pub stop: Option<unsafe extern "C" fn(share: *mut c_void)>,
    /// Watching. Gets ready to show one stream, or returns null with a message in
    /// `error`. Called on the main thread. `events` is valid during the call: copy
    /// it.
    ///
    /// If `view` is not null, a plugin that can draw by itself, without a detour
    /// through memory, puts there what the system's windows are made of: an NSView
    /// on macOS, an HWND of the calling thread on Windows, there is nothing for
    /// other systems yet. The client puts it into its window, and from then on decides about its place and size; the plugin
    /// fits the picture into it, keeps its proportions, and leaves the rest black.
    ///
    /// Otherwise the plugin hands over pictures. Every one has to be able to do
    /// that: if the window cannot take the view, the client closes the viewer, and
    /// opens another with null for `view`.
    pub watch: Option<
        unsafe extern "C" fn(
            events: *const RawWatchEvents,
            view: *mut *mut c_void,
            error: *mut c_char,
            error_size: u32,
        ) -> *mut c_void,
    >,
    /// Shows one access unit; `data` is valid during the call. `time` is on a
    /// 90 kHz clock, and may start anew. Returns 0, or anything else with a message
    /// in `error`; the client then goes on with a keyframe.
    pub decode: Option<
        unsafe extern "C" fn(
            viewer: *mut c_void,
            data: *const u8,
            size: u32,
            time: u64,
            error: *mut c_char,
            error_size: u32,
        ) -> i32,
    >,
    /// The window may still hold on to the view for a moment.
    pub close: Option<unsafe extern "C" fn(viewer: *mut c_void)>,
}

impl RawVideo {
    pub fn shares(&self) -> bool {
        self.share.is_some()
    }

    pub fn watches(&self) -> bool {
        self.watch.is_some()
    }

    /// Whether it has something to offer, and no part of it is incomplete.
    pub fn is_complete(&self) -> bool {
        let sharing = [
            self.list.is_some(),
            self.share.is_some(),
            self.set_bitrate.is_some(),
            self.request_keyframe.is_some(),
            self.stop.is_some(),
        ];
        let watching = [self.watch.is_some(), self.decode.is_some(), self.close.is_some()];
        let whole = |part: &[bool]| part.iter().all(|f| *f == part[0]);
        (self.shares() || self.watches()) && whole(&sharing) && whole(&watching)
    }
}

/// Something that can be shown: a screen or a window.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub id: String,
    pub title: String,
}

/// What the client asks for. The stream should fit into the limits, keep the
/// proportions, and have even sides.
#[derive(Debug, Clone)]
pub struct Request {
    pub source: String,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    /// Bits per second the network takes at first.
    pub bitrate: u32,
}

/// Takes the stream of one share, from any thread. Silent once it is stopped.
#[derive(Clone)]
pub struct Sink(Gate<RawShareEvents>);

impl Sink {
    /// The stream has this size, and would use this many bits per second at most.
    pub fn format(&self, width: u32, height: u32, bitrate: u32) {
        // SAFETY: the client's function, valid until the gate is closed.
        self.0.call(|e| unsafe { (e.format)(e.context, width, height, bitrate) });
    }

    pub fn packet(&self, time: u64, keyframe: bool, data: &[u8]) {
        let packet = RawPacket { time, keyframe: keyframe.into(), size: data.len() as u32, data: data.as_ptr() };
        // SAFETY: as above.
        self.0.call(|e| unsafe { (e.packet)(e.context, &raw const packet) });
    }

    /// It is over, without having been stopped.
    pub fn ended(&self, reason: &str) {
        let reason = CString::new(reason.replace('\0', "")).unwrap_or_default();
        // SAFETY: as above.
        self.0.call(|e| unsafe { (e.ended)(e.context, reason.as_ptr()) });
    }
}

/// Takes the pictures of one viewer, from any thread.
#[derive(Clone)]
pub struct Pictures(Gate<RawWatchEvents>);

impl Pictures {
    /// A picture for the client to draw: rows of `stride` bytes, 8-bit BGRA.
    pub fn send(&self, width: u32, height: u32, stride: u32, data: &[u8]) {
        assert!(data.len() as u64 >= u64::from(stride) * u64::from(height), "a picture is cut off");
        let picture = RawPicture { width, height, stride, data: data.as_ptr() };
        // SAFETY: the client's function, valid until the gate is closed.
        self.0.call(|e| unsafe { (e.picture)(e.context, &raw const picture) });
    }

    /// The view shows pictures of this size: for the first one, and whenever
    /// the size changes.
    pub fn drawn(&self, width: u32, height: u32) {
        // SAFETY: as above.
        self.0.call(|e| unsafe { (e.drawn)(e.context, width, height) });
    }
}

/// A screen that is being shown. Dropping it stops that.
/// [`Encoding`](crate::sharing::Encoding) does most of the work.
pub trait Share: Send {
    /// The network takes this many bits per second now.
    fn set_bitrate(&mut self, bitrate: u32);
    fn request_keyframe(&mut self);
}

/// Shows one stream.
pub trait Viewer: Send {
    /// Takes one access unit. After an error, the next one is a keyframe.
    fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String>;
    /// What it draws in, an `NSView` or an `HWND`. Null if it sends pictures.
    fn view(&self) -> *mut c_void {
        std::ptr::null_mut()
    }
}

#[derive(Clone, Copy)]
pub struct Sharing {
    /// Everything that can be shown, screens first. Runs on any thread, may be
    /// slow and may ask the user for permission.
    pub sources: fn() -> Result<Vec<Source>, String>,
    pub start: fn(Request, Sink) -> Result<Box<dyn Share>, String>,
}

/// Runs on the main thread. If the flag is set, the viewer may have a view of its
/// own; otherwise it has to send pictures.
pub type Watch = fn(bool, Pictures) -> Result<Box<dyn Viewer>, String>;

/// A video plugin; see [`export_video!`](crate::export_video). It may do only one
/// of the two.
#[derive(Clone, Copy)]
pub struct Video {
    pub sharing: Option<Sharing>,
    pub watch: Option<Watch>,
}

/// Exports a [`Video`](crate::video::Video), given as a constant expression.
#[macro_export]
macro_rules! export_video {
    ($video:expr) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn sleep_plugin_video() -> *const $crate::video::RawVideo {
            struct This;
            impl $crate::video::Describe for This {
                const VIDEO: $crate::video::Video = $video;
            }
            const { &$crate::video::export::<This>() }
        }
    };
}

/// Lets the C functions, which have no argument for it, find the plugin.
pub trait Describe {
    const VIDEO: Video;
}

pub const fn export<T: Describe>() -> RawVideo {
    let mut raw = RawVideo {
        abi_version: ABI_VERSION,
        list: None,
        share: None,
        set_bitrate: None,
        request_keyframe: None,
        stop: None,
        watch: None,
        decode: None,
        close: None,
    };
    if T::VIDEO.sharing.is_some() {
        raw.list = Some(list::<T>);
        raw.share = Some(share::<T>);
        raw.set_bitrate = Some(set_bitrate);
        raw.request_keyframe = Some(request_keyframe);
        raw.stop = Some(stop);
    }
    if T::VIDEO.watch.is_some() {
        raw.watch = Some(watch::<T>);
        raw.decode = Some(decode);
        raw.close = Some(close);
    }
    raw
}

type RunningShare = Running<dyn Share, RawShareEvents>;
type RunningViewer = Running<dyn Viewer, RawWatchEvents>;

unsafe extern "C" fn list<T: Describe>(add: Add, context: *mut c_void, error: *mut c_char, size: u32) -> i32 {
    // SAFETY: the client's buffer, and its function during its call.
    unsafe {
        let sources = guard(error, size, || (T::VIDEO.sharing.ok_or("не показывает экран")?.sources)());
        code(sources.map(|sources| {
            for source in sources {
                if let (Ok(id), Ok(title)) = (CString::new(source.id), CString::new(source.title)) {
                    add(context, id.as_ptr(), title.as_ptr());
                }
            }
        }))
    }
}

unsafe extern "C" fn share<T: Describe>(
    source: *const c_char,
    request: *const RawShareRequest,
    events: *const RawShareEvents,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    // SAFETY: the client's arguments, valid during the call.
    unsafe {
        let RawShareRequest { max_width, max_height, fps, bitrate } = request.read();
        let source = CStr::from_ptr(source).to_string_lossy().into_owned();
        let request = Request { source, max_width, max_height, fps, bitrate };
        let gate = Gate::new(events.read());
        let sink = Sink(gate.clone());
        RunningShare::open(gate, error, size, || {
            (T::VIDEO.sharing.ok_or("не показывает экран")?.start)(request, sink)
        })
    }
}

unsafe extern "C" fn set_bitrate(share: *mut c_void, bitrate: u32) {
    // SAFETY: comes from `share`.
    unsafe { RunningShare::tell(share, |s| s.set_bitrate(bitrate)) }
}

unsafe extern "C" fn request_keyframe(share: *mut c_void) {
    // SAFETY: comes from `share`.
    unsafe { RunningShare::tell(share, |s| s.request_keyframe()) }
}

unsafe extern "C" fn stop(share: *mut c_void) {
    // SAFETY: comes from `share` and is not used again.
    unsafe { RunningShare::close(share) }
}

unsafe extern "C" fn watch<T: Describe>(
    events: *const RawWatchEvents,
    view: *mut *mut c_void,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    // SAFETY: the client's arguments, valid during the call.
    unsafe {
        let gate = Gate::new(events.read());
        let pictures = Pictures(gate.clone());
        RunningViewer::open(gate, error, size, || {
            let viewer =
                T::VIDEO.watch.ok_or("не показывает чужой экран")?(!view.is_null(), pictures)?;
            if !view.is_null() {
                view.write(viewer.view());
            }
            Ok(viewer)
        })
    }
}

unsafe extern "C" fn decode(
    viewer: *mut c_void,
    data: *const u8,
    length: u32,
    time: u64,
    error: *mut c_char,
    size: u32,
) -> i32 {
    // SAFETY: `data` holds `length` bytes; `viewer` is from `watch`.
    unsafe {
        let data = if length == 0 { &[] } else { std::slice::from_raw_parts(data, length as usize) };
        RunningViewer::call(viewer, error, size, |v| v.decode(data, time))
    }
}

unsafe extern "C" fn close(viewer: *mut c_void) {
    // SAFETY: `viewer` is from `watch` and is not used again.
    unsafe { RunningViewer::close(viewer) }
}
