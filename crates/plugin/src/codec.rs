//! Video codecs: their C interface, and the adapter from [`Codec`] to it. A plugin calls [`export_codec!`](crate::export_codec).

use std::any::Any;
use std::ffi::{c_char, c_void};

use crate::export::{Gate, Running};
use crate::raw::ABI_VERSION;
use crate::screen::Frame;

pub const ENTRY: &str = "sleep_plugin_codec";
pub type Entry = unsafe extern "C" fn() -> *const RawCodec;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Of the stream. Frames of another size are to be scaled.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bits per second.
    pub bitrate: u32,
}

#[repr(C)]
pub struct RawPacket {
    /// As passed to `encode`.
    pub time: u64,
    /// 0 or 1.
    pub keyframe: u32,
    pub size: u32,
    /// Valid during the call.
    pub data: *const u8,
}

/// Takes a packet, from any thread, in the order of the frames.
pub type OnPacket = unsafe extern "C" fn(context: *mut c_void, packet: *const RawPacket);

/// Both functions may be called from any thread, until `close_decoder` returns.
#[repr(C)]
pub struct RawDecoderEvents {
    /// Pass it back.
    pub context: *mut c_void,
    /// Hands over a picture that was not drawn in a view, in BGRA.
    pub picture: unsafe extern "C" fn(context: *mut c_void, picture: *const Frame),
    /// The view shows pictures of this size: for the first one, and whenever the
    /// size changes.
    pub drawn: unsafe extern "C" fn(context: *mut c_void, width: u32, height: u32),
}

/// What `sleep_plugin_codec()` returns: an encoder, a decoder or both.
///
/// Of the plugins the user allows, the client takes the encoder and the decoder
/// that were switched on last. The other side of a call may use another plugin,
/// so the stream is always H.264, Annex B, up to the constrained high profile:
/// no B-frames, one reference picture, parameter sets in front of every
/// keyframe, one access unit at a time, and the BT.601 matrix.
///
/// The functions of one encoder or decoder are never called at the same time,
/// but maybe on different threads.
#[repr(C)]
pub struct RawCodec {
    pub abi_version: u32,
    /// The kinds of frames `encode` takes, best first. They are passed on to the
    /// plugin that captures the screen. Unused without an encoder.
    pub format_count: u32,
    pub formats: *const u32,
    /// Opens an encoder, or returns null with a message in `error`. `packet` may
    /// be called until `close_encoder` returns. A plugin has all four functions
    /// of the encoder, or this one is null.
    pub open_encoder: Option<
        unsafe extern "C" fn(
            config: *const EncoderConfig,
            packet: OnPacket,
            context: *mut c_void,
            error: *mut c_char,
            error_size: u32,
        ) -> *mut c_void,
    >,
    /// Takes the frame over: it has to be released even if this fails. `time` is
    /// on a 90 kHz clock. The first frame is always a keyframe, others if
    /// `keyframe` is not 0. Returns 0, or anything else with a message in
    /// `error`.
    pub encode: Option<
        unsafe extern "C" fn(
            encoder: *mut c_void,
            frame: *const Frame,
            time: u64,
            keyframe: u32,
            error: *mut c_char,
            error_size: u32,
        ) -> i32,
    >,
    pub set_bitrate: Option<unsafe extern "C" fn(encoder: *mut c_void, bitrate: u32)>,
    pub close_encoder: Option<unsafe extern "C" fn(encoder: *mut c_void)>,
    /// Opens a decoder, or returns null with a message in `error`. With a `view`
    /// from `open_view` it draws the pictures there, and reports their size.
    /// Without one, `view` is null, it hands them over. Every decoder has to be
    /// able to do that: not all systems can show a view. `events` is valid
    /// during the call: copy it. A plugin has all three functions of the
    /// decoder, or this one is null.
    pub open_decoder: Option<
        unsafe extern "C" fn(
            view: *mut c_void,
            events: *const RawDecoderEvents,
            error: *mut c_char,
            error_size: u32,
        ) -> *mut c_void,
    >,
    /// Decodes one access unit; `data` is valid during the call. `time` is that
    /// of the picture, on a 90 kHz clock, and may start anew. Returns 0, or
    /// anything else with a message in `error`; the client then goes on with a
    /// keyframe.
    pub decode: Option<
        unsafe extern "C" fn(
            decoder: *mut c_void,
            data: *const u8,
            size: u32,
            time: u64,
            error: *mut c_char,
            error_size: u32,
        ) -> i32,
    >,
    pub close_decoder: Option<unsafe extern "C" fn(decoder: *mut c_void)>,
    /// Opens a view, or returns null with a message in `error`. For a plugin that
    /// shows pictures itself, without a detour through memory; null for others.
    /// Called on the main thread.
    ///
    /// `platform_view` receives what the system's windows are made of: an NSView
    /// on macOS, in no other view yet. The client puts it into its window, and
    /// from then on decides about its place and size; the plugin fits the picture
    /// into it, keeps its proportions, and leaves the rest black. If the window
    /// cannot take it, the client closes the view and does without.
    pub open_view: Option<
        unsafe extern "C" fn(platform_view: *mut *mut c_void, error: *mut c_char, error_size: u32) -> *mut c_void,
    >,
    /// Called once no decoder uses the view any more, from any thread. The window
    /// may still hold on to the platform's view for a moment.
    pub close_view: Option<unsafe extern "C" fn(view: *mut c_void)>,
}

// SAFETY: descriptions are never written after they are built.
unsafe impl Send for RawCodec {}
unsafe impl Sync for RawCodec {}

struct PacketEvents {
    context: *mut c_void,
    packet: OnPacket,
}

/// Takes the packets of one encoder, from any thread.
#[derive(Clone)]
pub struct Packets(Gate<PacketEvents>);

impl Packets {
    pub fn send(&self, time: u64, keyframe: bool, data: &[u8]) {
        let packet = RawPacket { time, keyframe: keyframe.into(), size: data.len() as u32, data: data.as_ptr() };
        // SAFETY: the client's function, valid until the gate is closed.
        self.0.call(|e| unsafe { (e.packet)(e.context, &raw const packet) });
    }
}

/// Takes the pictures of one decoder, from any thread.
#[derive(Clone)]
pub struct Pictures(Gate<RawDecoderEvents>);

impl Pictures {
    /// Hands over a BGRA picture that was not drawn in a view.
    pub fn send(&self, picture: Frame) {
        // SAFETY: the client's function, valid until the gate is closed. The
        // client takes the picture over.
        self.0.call(|e| unsafe { (e.picture)(e.context, &raw const *std::mem::ManuallyDrop::new(picture)) });
    }

    /// The view shows pictures of this size: for the first one, and whenever
    /// the size changes.
    pub fn drawn(&self, width: u32, height: u32) {
        // SAFETY: the client's function, valid until the gate is closed.
        self.0.call(|e| unsafe { (e.drawn)(e.context, width, height) });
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

type RunningEncoder = Running<dyn Encoder, PacketEvents>;
type RunningDecoder = Running<dyn Decoder, RawDecoderEvents>;
type RunningView = Running<dyn View>;

unsafe extern "C" fn open_encoder<T: Describe>(
    config: *const EncoderConfig,
    packet: OnPacket,
    context: *mut c_void,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    let gate = Gate::new(PacketEvents { context, packet });
    let packets = Packets(gate.clone());
    // SAFETY: the client's arguments, valid during the call.
    unsafe {
        RunningEncoder::open(gate, error, size, || T::CODEC.encoder.ok_or("не кодирует")?(*config, packets))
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
    // SAFETY: `encoder` is from `open_encoder`.
    unsafe { RunningEncoder::tell(encoder, |e| e.set_bitrate(bitrate)) }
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
        let gate = Gate::new(events.read());
        let pictures = Pictures(gate.clone());
        let view = RunningView::get(view);
        RunningDecoder::open(gate, error, size, || T::CODEC.decoder.ok_or("не декодирует")?(view, pictures))
    }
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

unsafe extern "C" fn open_view<T: Describe>(
    platform_view: *mut *mut c_void,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    // SAFETY: the client's arguments, valid during the call.
    unsafe {
        RunningView::open(Gate::new(()), error, size, || {
            let view = T::CODEC.view.ok_or("нет представления")?()?;
            platform_view.write(view.platform_view());
            Ok(view)
        })
    }
}

unsafe extern "C" fn close_view(view: *mut c_void) {
    // SAFETY: `view` is from `open_view` and is not used again.
    unsafe { RunningView::close(view) }
}
