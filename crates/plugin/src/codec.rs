//! Video codecs: `include/sleep_codec.h` in Rust, and the adapter from
//! [`Codec`] to it. A plugin calls [`export_codec!`](crate::export_codec).

use std::any::Any;
use std::ffi::{c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, PoisonError, RwLock};

use crate::raw::{ABI_VERSION, PANIC, report};
use crate::screen::Frame;

pub const ENTRY: &str = "sleep_plugin_codec";
pub type Entry = unsafe extern "C" fn() -> *const RawCodec;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Output size. Input of another size is scaled.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

#[repr(C)]
pub struct RawPacket {
    pub time: u64,
    pub keyframe: u32,
    pub size: u32,
    pub data: *const u8,
}

pub type OnPacket = unsafe extern "C" fn(*mut c_void, *const RawPacket);
pub type OnPicture = unsafe extern "C" fn(*mut c_void, *const Frame);
pub type OnDrawn = unsafe extern "C" fn(*mut c_void, u32, u32);

#[repr(C)]
pub struct RawDecoderEvents {
    pub context: *mut c_void,
    pub picture: OnPicture,
    pub drawn: OnDrawn,
}

#[repr(C)]
pub struct RawCodec {
    pub abi_version: u32,
    pub format_count: u32,
    pub formats: *const u32,
    pub open_encoder:
        Option<unsafe extern "C" fn(*const EncoderConfig, OnPacket, *mut c_void, *mut c_char, u32) -> *mut c_void>,
    pub encode: Option<unsafe extern "C" fn(*mut c_void, *const Frame, u64, u32, *mut c_char, u32) -> i32>,
    pub set_bitrate: Option<unsafe extern "C" fn(*mut c_void, u32)>,
    pub close_encoder: Option<unsafe extern "C" fn(*mut c_void)>,
    pub open_decoder:
        Option<unsafe extern "C" fn(*mut c_void, *const RawDecoderEvents, *mut c_char, u32) -> *mut c_void>,
    pub decode: Option<unsafe extern "C" fn(*mut c_void, *const u8, u32, u64, *mut c_char, u32) -> i32>,
    pub close_decoder: Option<unsafe extern "C" fn(*mut c_void)>,
    pub open_view: Option<unsafe extern "C" fn(*mut *mut c_void, *mut c_char, u32) -> *mut c_void>,
    pub close_view: Option<unsafe extern "C" fn(*mut c_void)>,
}

// SAFETY: descriptions are never written after they are built.
unsafe impl Send for RawCodec {}
unsafe impl Sync for RawCodec {}

struct Callback<F> {
    function: F,
    context: *mut c_void,
}

// SAFETY: the interface allows calls from any thread.
unsafe impl<F> Send for Callback<F> {}
unsafe impl<F> Sync for Callback<F> {}

type Shared<F> = Arc<RwLock<Option<Callback<F>>>>;

fn shared<F>(function: F, context: *mut c_void) -> Shared<F> {
    Arc::new(RwLock::new(Some(Callback { function, context })))
}

/// Waits for a call that is being made; whatever comes later is dropped.
fn close<F>(callback: &Shared<F>) {
    *callback.write().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Takes the packets of one encoder, from any thread.
#[derive(Clone)]
pub struct Packets(Shared<OnPacket>);

impl Packets {
    pub fn send(&self, time: u64, keyframe: bool, data: &[u8]) {
        if let Some(c) = &*self.0.read().unwrap_or_else(PoisonError::into_inner) {
            let packet = RawPacket { time, keyframe: keyframe.into(), size: data.len() as u32, data: data.as_ptr() };
            // SAFETY: the client's function, valid until `close`.
            unsafe { (c.function)(c.context, &raw const packet) }
        }
    }
}

/// Takes the pictures of one decoder, from any thread.
#[derive(Clone)]
pub struct Pictures(Shared<(OnPicture, OnDrawn)>);

impl Pictures {
    /// Hands over a BGRA picture that was not drawn in a view.
    pub fn send(&self, picture: Frame) {
        if let Some(c) = &*self.0.read().unwrap_or_else(PoisonError::into_inner) {
            // SAFETY: the client's function, valid until `close`. The client
            // takes the picture over.
            unsafe { (c.function.0)(c.context, &raw const *std::mem::ManuallyDrop::new(picture)) }
        }
    }

    /// The view shows pictures of this size: for the first one, and whenever
    /// the size changes.
    pub fn drawn(&self, width: u32, height: u32) {
        if let Some(c) = &*self.0.read().unwrap_or_else(PoisonError::into_inner) {
            // SAFETY: the client's function, valid until `close`.
            unsafe { (c.function.1)(c.context, width, height) }
        }
    }
}

pub trait Encoder: Send {
    /// `time` is on a 90 kHz clock. The first packet is always a keyframe.
    fn encode(&mut self, frame: Frame, time: u64, keyframe: bool) -> Result<(), String>;
    fn set_bitrate(&mut self, bitrate: u32);
}

pub trait Decoder: Send {
    /// Decodes one access unit. After an error, the next one is a keyframe.
    fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String>;
}

/// Something of the system's own that decoders draw in. Dropped on any thread.
pub trait View: Any + Send + Sync {
    /// An `NSView` on macOS.
    fn platform_view(&self) -> *mut c_void;
}

pub type OpenEncoder = fn(EncoderConfig, Packets) -> Result<Box<dyn Encoder>, String>;
pub type OpenDecoder = fn(Option<&dyn View>, Pictures) -> Result<Box<dyn Decoder>, String>;
pub type OpenView = fn() -> Result<Box<dyn View>, String>;

/// A codec plugin; see [`export_codec!`](crate::export_codec).
pub struct Codec {
    /// The kinds of frames the encoder takes, best first.
    pub formats: &'static [u32],
    /// A plugin may do only one of the two.
    pub encoder: Option<OpenEncoder>,
    /// Draws in the view, if it gets one, or else sends pictures in BGRA.
    pub decoder: Option<OpenDecoder>,
    /// Called on the main thread. The client does without if its window cannot
    /// show the view.
    pub view: Option<OpenView>,
}

/// Exports a [`Codec`](crate::codec::Codec), given as a constant expression.
#[macro_export]
macro_rules! export_codec {
    ($codec:expr) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn sleep_plugin_codec() -> *const $crate::codec::RawCodec {
            struct This;
            impl $crate::codec::Describe for This {
                const CODEC: $crate::codec::Codec = $codec;
            }
            const { &$crate::codec::export::<This>() }
        }
    };
}

/// Lets the C functions, which have no argument for it, find the plugin.
pub trait Describe {
    const CODEC: Codec;
}

pub const fn export<T: Describe>() -> RawCodec {
    RawCodec {
        abi_version: ABI_VERSION,
        format_count: T::CODEC.formats.len() as u32,
        formats: T::CODEC.formats.as_ptr(),
        open_encoder: if T::CODEC.encoder.is_some() { Some(open_encoder::<T>) } else { None },
        encode: Some(encode),
        set_bitrate: Some(set_bitrate),
        close_encoder: Some(close_encoder),
        open_decoder: if T::CODEC.decoder.is_some() { Some(open_decoder::<T>) } else { None },
        decode: Some(decode),
        close_decoder: Some(close_decoder),
        open_view: if T::CODEC.view.is_some() { Some(open_view::<T>) } else { None },
        close_view: Some(close_view),
    }
}

struct Running<T: ?Sized, F> {
    inner: Option<Box<T>>,
    callback: Shared<F>,
}

type RunningEncoder = Running<dyn Encoder, OnPacket>;
type RunningDecoder = Running<dyn Decoder, (OnPicture, OnDrawn)>;

impl<T: ?Sized, F> Running<T, F> {
    /// # Safety
    /// `error` must have room for `size` bytes.
    unsafe fn open(
        callback: Shared<F>,
        error: *mut c_char,
        size: u32,
        open: impl FnOnce() -> Result<Box<T>, String>,
    ) -> *mut c_void {
        match catch_unwind(AssertUnwindSafe(open)).unwrap_or_else(|_| Err(PANIC.into())) {
            Ok(inner) => Box::into_raw(Box::new(Self { inner: Some(inner), callback })).cast(),
            Err(e) => {
                close(&callback);
                // SAFETY: guaranteed by the caller.
                unsafe { report(&e, error, size) };
                std::ptr::null_mut()
            }
        }
    }

    /// # Safety
    /// `this` must come from `open`, and not be in use.
    unsafe fn call(
        this: *mut c_void,
        error: *mut c_char,
        size: u32,
        call: impl FnOnce(&mut T) -> Result<(), String>,
    ) -> i32 {
        // SAFETY: guaranteed by the caller.
        let this = unsafe { &mut *this.cast::<Self>() };
        let Some(inner) = &mut this.inner else { return 1 };
        match catch_unwind(AssertUnwindSafe(|| call(inner))).unwrap_or_else(|_| Err(PANIC.into())) {
            Ok(()) => 0,
            Err(e) => {
                // SAFETY: the client's buffer.
                unsafe { report(&e, error, size) };
                1
            }
        }
    }

    /// # Safety
    /// `this` must come from `open`, and not be used again.
    unsafe fn close(this: *mut c_void) {
        // SAFETY: guaranteed by the caller.
        let mut this = unsafe { Box::from_raw(this.cast::<Self>()) };
        close(&this.callback);
        let _ = catch_unwind(AssertUnwindSafe(|| drop(this.inner.take())));
    }
}

unsafe extern "C" fn open_encoder<T: Describe>(
    config: *const EncoderConfig,
    packet: OnPacket,
    context: *mut c_void,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    let callback = shared(packet, context);
    let packets = Packets(callback.clone());
    // SAFETY: the client's arguments, valid during the call.
    unsafe {
        RunningEncoder::open(callback, error, size, || {
            T::CODEC.encoder.ok_or("не кодирует")?(*config, packets)
        })
    }
}

unsafe extern "C" fn encode(
    encoder: *mut c_void,
    frame: *const Frame,
    time: u64,
    keyframe: u32,
    error: *mut c_char,
    size: u32,
) -> i32 {
    // SAFETY: the client hands the frame over; `encoder` is from `open_encoder`.
    unsafe {
        let frame = frame.read();
        RunningEncoder::call(encoder, error, size, |e| e.encode(frame, time, keyframe != 0))
    }
}

unsafe extern "C" fn set_bitrate(encoder: *mut c_void, bitrate: u32) {
    // SAFETY: `encoder` is from `open_encoder`; no message is written.
    unsafe {
        RunningEncoder::call(encoder, std::ptr::null_mut(), 0, |e| {
            e.set_bitrate(bitrate);
            Ok(())
        });
    }
}

unsafe extern "C" fn close_encoder(encoder: *mut c_void) {
    // SAFETY: `encoder` is from `open_encoder` and is not used again.
    unsafe { RunningEncoder::close(encoder) }
}

unsafe extern "C" fn open_decoder<T: Describe>(
    view: *mut c_void,
    events: *const RawDecoderEvents,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    // SAFETY: the client's arguments, valid during the call; `view` is null or
    // from `open_view`, and stays open longer than the decoder.
    unsafe {
        let RawDecoderEvents { context, picture, drawn } = events.read();
        let callback = shared((picture, drawn), context);
        let pictures = Pictures(callback.clone());
        let view = view.cast::<Box<dyn View>>().as_ref().map(|v| &**v);
        RunningDecoder::open(callback, error, size, || {
            T::CODEC.decoder.ok_or("не декодирует")?(view, pictures)
        })
    }
}

unsafe extern "C" fn open_view<T: Describe>(
    platform_view: *mut *mut c_void,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    let open = || {
        let view = T::CODEC.view.ok_or("нет представления")?()?;
        let platform = view.platform_view();
        Ok((view, platform))
    };
    // SAFETY: the client's arguments, valid during the call.
    unsafe {
        match catch_unwind(open).unwrap_or_else(|_| Err(PANIC.into())) {
            Ok((view, platform)) => {
                platform_view.write(platform);
                Box::into_raw(Box::new(view)).cast()
            }
            Err(e) => {
                let e: String = e;
                report(&e, error, size);
                std::ptr::null_mut()
            }
        }
    }
}

unsafe extern "C" fn close_view(view: *mut c_void) {
    // SAFETY: `view` is from `open_view` and is not used again.
    let view = unsafe { Box::from_raw(view.cast::<Box<dyn View>>()) };
    let _ = catch_unwind(AssertUnwindSafe(|| drop(view)));
}

unsafe extern "C" fn decode(
    decoder: *mut c_void,
    data: *const u8,
    length: u32,
    time: u64,
    error: *mut c_char,
    size: u32,
) -> i32 {
    // SAFETY: `data` holds `length` bytes; `decoder` is from `open_decoder`.
    unsafe {
        let data = if length == 0 { &[] } else { std::slice::from_raw_parts(data, length as usize) };
        RunningDecoder::call(decoder, error, size, |d| d.decode(data, time))
    }
}

unsafe extern "C" fn close_decoder(decoder: *mut c_void) {
    // SAFETY: `decoder` is from `open_decoder` and is not used again.
    unsafe { RunningDecoder::close(decoder) }
}
