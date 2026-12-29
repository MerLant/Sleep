//! The choice of a codec, and the client's side of `sleep_codec.h`.

use std::ffi::c_void;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use libloading::Library;
use sleep_plugin::codec::{self, EncoderConfig, RawCodec, RawDecoderEvents, RawPacket};
use sleep_plugin::host::{ErrorBuffer, PLUGIN_FILE, check_version, slice};
use sleep_plugin::screen;
use tracing::warn;

use crate::{Frame, Packet, VideoError};

struct Plugin {
    folder: String,
    raw: &'static RawCodec,
}

/// Plugins stay loaded until the client exits.
static LOADED: RwLock<Vec<&'static Plugin>> = RwLock::new(vec![]);

/// Loads the plugin in `directory` into this process, which runs its code with
/// all of our rights. Returns whether it has a video codec.
pub fn load_plugin(directory: &Path) -> Result<bool, String> {
    let folder = directory.file_name().and_then(|n| n.to_str()).ok_or("непонятное имя папки")?;
    let mut loaded = LOADED.write().unwrap_or_else(PoisonError::into_inner);
    if loaded.iter().any(|p| p.folder == folder) {
        return Ok(true);
    }
    // SAFETY: this runs foreign code; the user has agreed to that.
    let library = unsafe { Library::new(directory.join(PLUGIN_FILE)) }.map_err(|e| e.to_string())?;
    // Leaked: its code is used until the client exits.
    let library: &'static Library = Box::leak(Box::new(library));
    // SAFETY: the types are those of sleep_codec.h, and what is returned
    // stays valid forever, as it requires.
    let raw = unsafe {
        let Ok(entry) = library.get::<codec::Entry>(codec::ENTRY.as_bytes()) else { return Ok(false) };
        entry().as_ref().ok_or("плагин ничего не описал")?
    };
    loaded.push(check(folder, raw)?);
    Ok(true)
}

fn check(folder: &str, raw: &'static RawCodec) -> Result<&'static Plugin, String> {
    check_version(raw.abi_version)?;
    let encodes = raw.open_encoder.is_some();
    let encoder = raw.encode.is_some() && raw.set_bitrate.is_some() && raw.close_encoder.is_some();
    let formats = !raw.formats.is_null() && raw.format_count > 0;
    let decodes = raw.open_decoder.is_some();
    let decoder = raw.decode.is_some() && raw.close_decoder.is_some();
    let view = raw.open_view.is_none() || raw.close_view.is_some();
    if !(encodes || decodes) || encodes && !(encoder && formats) || decodes && !decoder || !view {
        return Err("в плагине нет обязательных функций".into());
    }
    Ok(Box::leak(Box::new(Plugin { folder: folder.into(), raw })))
}

/// The codec of a plugin.
#[derive(Clone, Copy)]
pub struct Codec(&'static Plugin);

/// Of these plugins, given by folder in the order they were switched on, the
/// last one that fits: what the user has just added is what they want.
fn choose(folders: &[String], fits: impl Fn(&RawCodec) -> bool) -> Option<Codec> {
    let loaded = LOADED.read().unwrap_or_else(PoisonError::into_inner);
    let find = |folder: &String| loaded.iter().find(|p| p.folder == *folder && fits(p.raw));
    folders.iter().rev().find_map(find).map(|p| Codec(p))
}

impl Codec {
    pub fn for_encoding(folders: &[String]) -> Option<Self> {
        choose(folders, |raw| raw.open_encoder.is_some())
    }

    pub fn for_decoding(folders: &[String]) -> Option<Self> {
        choose(folders, |raw| raw.open_decoder.is_some())
    }

    /// A codec that is linked in, for the tests of a plugin.
    pub fn from_raw(name: &str, raw: &'static RawCodec) -> Result<Self, String> {
        check(name, raw).map(Self)
    }

    /// Folder name of the plugin.
    pub fn plugin(self) -> &'static str {
        &self.0.folder
    }

    /// The kinds of frames its encoder takes, best first.
    pub fn formats(self) -> &'static [u32] {
        // SAFETY: the interface promises that the list lives forever.
        unsafe { slice(self.0.raw.formats, self.0.raw.format_count) }
    }

    /// Opens a view that a decoder can draw in, if the plugin has such a thing.
    /// Main thread only.
    pub fn open_view(self) -> Result<Option<View>, VideoError> {
        let Some(open) = self.0.raw.open_view else { return Ok(None) };
        let (mut platform, mut error) = (std::ptr::null_mut(), ErrorBuffer::default());
        let size = error.size();
        // SAFETY: valid arguments, on the main thread.
        let view = unsafe { open(&mut platform, error.pointer(), size) };
        if view.is_null() {
            return Err(VideoError::Codec(error.message()));
        }
        // Closes it if the platform's part is missing.
        let view = View { codec: self, view, platform };
        Ok((!platform.is_null()).then_some(view))
    }
}

/// What a plugin draws pictures in. Can be dropped on any thread; decoders that
/// use it keep it open.
pub struct View {
    codec: Codec,
    view: *mut c_void,
    platform: *mut c_void,
}

// SAFETY: the interface lets it be used by decoders, and closed, on any thread.
unsafe impl Send for View {}
unsafe impl Sync for View {}

impl View {
    /// What the system's windows are made of, for GPUI's `NativeView`.
    pub fn platform_view(&self) -> Option<NonNull<c_void>> {
        NonNull::new(self.platform)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        if let Some(close) = self.codec.0.raw.close_view {
            // SAFETY: decoders hold a reference, so none uses it any more.
            unsafe { close(self.view) }
        }
    }
}

type OnPacket = Mutex<Box<dyn FnMut(Packet) + Send>>;

pub struct Encoder {
    codec: Codec,
    encoder: *mut c_void,
    on_packet: *mut OnPacket,
}

// SAFETY: the interface has no thread requirements, `&mut self` serialises our
// calls, and the callback is behind a mutex.
unsafe impl Send for Encoder {}

impl Encoder {
    /// `on_packet` runs on any thread.
    pub fn new(
        codec: Codec,
        config: EncoderConfig,
        on_packet: impl FnMut(Packet) + Send + 'static,
    ) -> Result<Self, VideoError> {
        let open = codec.0.raw.open_encoder.ok_or_else(missing)?;
        let on_packet: *mut OnPacket = Box::into_raw(Box::new(Mutex::new(Box::new(on_packet))));
        let mut error = ErrorBuffer::default();
        let size = error.size();
        // SAFETY: valid arguments; `on_packet` lives until the encoder is closed.
        let encoder = unsafe { open(&config, packet, on_packet.cast(), error.pointer(), size) };
        if encoder.is_null() {
            // SAFETY: there is no encoder that could use it.
            drop(unsafe { Box::from_raw(on_packet) });
            return Err(VideoError::Codec(error.message()));
        }
        Ok(Self { codec, encoder, on_packet })
    }

    /// Queues a frame of one of the codec's [formats](Codec::formats); the
    /// packet arrives through the callback.
    pub fn encode(&mut self, frame: &Frame, time: u64, keyframe: bool) -> Result<(), VideoError> {
        let encode = self.codec.0.raw.encode.ok_or_else(missing)?;
        // Before the plugin has to cope with something it did not ask for.
        if !self.codec.formats().contains(&frame.kind()) {
            return Err(VideoError::BadFrame("the encoder does not take this format"));
        }
        // The plugin takes it over, and releases it.
        let frame = std::mem::ManuallyDrop::new(frame.share());
        // SAFETY: a live encoder and valid arguments.
        call(|error, size| unsafe { encode(self.encoder, &raw const *frame, time, keyframe.into(), error, size) })
    }

    pub fn set_bitrate(&mut self, bitrate: u32) {
        if let Some(set) = self.codec.0.raw.set_bitrate {
            // SAFETY: a live encoder.
            unsafe { set(self.encoder, bitrate) }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: once it is closed the plugin sends nothing, so the callback
        // can go.
        unsafe {
            if let Some(close) = self.codec.0.raw.close_encoder {
                close(self.encoder);
            }
            drop(Box::from_raw(self.on_packet));
        }
    }
}

unsafe extern "C" fn packet(context: *mut c_void, packet: *const RawPacket) {
    // SAFETY: `context` is the callback of a live encoder, and the packet is
    // valid during the call.
    let (on_packet, packet, data) = unsafe {
        let packet = &*packet;
        if packet.data.is_null() || packet.size == 0 {
            return;
        }
        (&*context.cast::<OnPacket>(), packet, std::slice::from_raw_parts(packet.data, packet.size as usize))
    };
    let packet = Packet { time: packet.time, keyframe: packet.keyframe != 0, data: data.into() };
    (on_packet.lock().unwrap_or_else(PoisonError::into_inner))(packet);
}

/// What a decoder reports.
pub enum Output {
    /// A picture in memory, for the client to show.
    Picture(Frame),
    /// The view shows pictures of this size from now on.
    Drawn { width: u32, height: u32 },
}

type OnOutput = Mutex<Box<dyn FnMut(Output) + Send>>;

pub struct Decoder {
    codec: Codec,
    decoder: *mut c_void,
    on_output: *mut OnOutput,
    /// Closed after the decoder.
    _view: Option<Arc<View>>,
}

// SAFETY: as for `Encoder`.
unsafe impl Send for Decoder {}

impl Decoder {
    /// Draws in the view, or else hands pictures over in memory. `on_output`
    /// runs on any thread.
    pub fn new(
        codec: Codec,
        view: Option<Arc<View>>,
        on_output: impl FnMut(Output) + Send + 'static,
    ) -> Result<Self, VideoError> {
        let open = codec.0.raw.open_decoder.ok_or_else(missing)?;
        if view.as_ref().is_some_and(|v| !std::ptr::eq(v.codec.0.raw, codec.0.raw)) {
            return Err(VideoError::Codec("представление открыл другой плагин".into()));
        }
        let raw_view = view.as_ref().map_or(std::ptr::null_mut(), |v| v.view);
        let on_output: *mut OnOutput = Box::into_raw(Box::new(Mutex::new(Box::new(on_output))));
        let events = RawDecoderEvents { context: on_output.cast(), picture, drawn };
        let mut error = ErrorBuffer::default();
        let size = error.size();
        // SAFETY: valid arguments; `on_output` and the view live until the
        // decoder is closed.
        let decoder = unsafe { open(raw_view, &events, error.pointer(), size) };
        if decoder.is_null() {
            // SAFETY: there is no decoder that could use it.
            drop(unsafe { Box::from_raw(on_output) });
            return Err(VideoError::Codec(error.message()));
        }
        Ok(Self { codec, decoder, on_output, _view: view })
    }

    /// Decodes one access unit. After an error, resume with a keyframe.
    pub fn decode(&mut self, data: &[u8], time: u64) -> Result<(), VideoError> {
        let decode = self.codec.0.raw.decode.ok_or_else(missing)?;
        // SAFETY: a live decoder and valid arguments.
        call(|error, size| unsafe { decode(self.decoder, data.as_ptr(), data.len() as u32, time, error, size) })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: as for `Encoder`.
        unsafe {
            if let Some(close) = self.codec.0.raw.close_decoder {
                close(self.decoder);
            }
            drop(Box::from_raw(self.on_output));
        }
    }
}

/// # Safety
/// `context` must be the callback of a live decoder.
unsafe fn report(context: *mut c_void, output: Output) {
    // SAFETY: guaranteed by the caller.
    let on_output = unsafe { &*context.cast::<OnOutput>() };
    (on_output.lock().unwrap_or_else(PoisonError::into_inner))(output);
}

unsafe extern "C" fn picture(context: *mut c_void, picture: *const screen::Frame) {
    // SAFETY: `context` is ours, and the plugin hands over a valid frame.
    unsafe {
        match Frame::from_raw(picture.read()) {
            Ok(p) if p.kind() == screen::BGRA => report(context, Output::Picture(p)),
            Ok(_) => warn!("skipping a picture that is not in memory"),
            Err(e) => warn!("skipping a picture: {e}"),
        }
    }
}

unsafe extern "C" fn drawn(context: *mut c_void, width: u32, height: u32) {
    // SAFETY: `context` is ours.
    unsafe { report(context, Output::Drawn { width, height }) }
}

fn missing() -> VideoError {
    VideoError::Codec("в плагине нет обязательных функций".into())
}

fn call(f: impl FnOnce(*mut std::ffi::c_char, u32) -> i32) -> Result<(), VideoError> {
    let mut error = ErrorBuffer::default();
    let size = error.size();
    if f(error.pointer(), size) == 0 { Ok(()) } else { Err(VideoError::Codec(error.message())) }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

    use sleep_plugin::codec::{Describe, Packets, Pictures, export};

    use super::*;

    /// "Encodes" a frame as its first pixel, and decodes that. Refuses streams
    /// wider than 100 and data that starts with 255.
    struct Test;
    impl Describe for Test {
        const CODEC: codec::Codec = codec::Codec {
            formats: &[screen::PIXEL_BUFFER, screen::BGRA],
            encoder: Some(|config, packets| {
                if config.width > 100 {
                    Err("слишком широко".into())
                } else {
                    Ok(Box::new(TestEncoder(packets)))
                }
            }),
            decoder: Some(|view, pictures| Ok(Box::new(TestDecoder(view.is_some(), pictures)))),
            view: Some(|| Ok(Box::new(TestView))),
        };
    }
    static RAW: RawCodec = export::<Test>();

    /// Somebody's faster viewer.
    struct Viewer;
    impl Describe for Viewer {
        const CODEC: codec::Codec =
            codec::Codec { formats: &[], encoder: None, decoder: Test::CODEC.decoder, view: None };
    }
    static VIEWER: RawCodec = export::<Viewer>();

    struct TestEncoder(Packets);
    impl codec::Encoder for TestEncoder {
        fn encode(&mut self, frame: screen::Frame, time: u64, keyframe: bool) -> Result<(), String> {
            // SAFETY: a frame of at least one BGRA pixel.
            self.0.send(time, keyframe, unsafe { std::slice::from_raw_parts(frame.data.cast(), 4) });
            Ok(())
        }
        fn set_bitrate(&mut self, _: u32) {}
    }
    impl Drop for TestEncoder {
        fn drop(&mut self) {
            // Too late: must not reach the client.
            self.0.send(0, false, &[0]);
        }
    }

    static OPEN_VIEWS: AtomicU32 = AtomicU32::new(0);
    struct TestView;
    impl codec::View for TestView {
        fn platform_view(&self) -> *mut c_void {
            OPEN_VIEWS.fetch_add(1, Ordering::Relaxed);
            NonNull::<u8>::dangling().as_ptr().cast()
        }
    }
    impl Drop for TestView {
        fn drop(&mut self) {
            OPEN_VIEWS.fetch_sub(1, Ordering::Relaxed);
        }
    }

    struct TestDecoder(bool, Pictures);
    impl codec::Decoder for TestDecoder {
        fn decode(&mut self, data: &[u8], _: u64) -> Result<(), String> {
            if data[0] == 255 {
                return Err("не понимаю".into());
            }
            if self.0 {
                self.1.drawn(data[0].into(), data[1].into());
            } else {
                self.1.send(screen::Frame::bgra(1, 1, 4, data.to_vec()));
            }
            Ok(())
        }
    }

    const CONFIG: EncoderConfig = EncoderConfig { width: 64, height: 64, fps: 30, bitrate: 1_000_000 };

    #[test]
    fn packets_and_pictures_cross_the_interface() {
        let codec = Codec::from_raw("test", &RAW).unwrap();
        assert_eq!((codec.plugin(), codec.formats()), ("test", &[screen::PIXEL_BUFFER, screen::BGRA][..]));
        let (tx, packets) = mpsc::channel();
        let mut encoder = Encoder::new(codec, CONFIG, move |p| drop(tx.send(p))).unwrap();
        let frame = Frame::bgra(1, 1, 4, vec![1, 2, 3, 4]).unwrap();
        // The frame is shared, and can be sent again.
        encoder.encode(&frame, 7, true).unwrap();
        encoder.encode(&frame, 8, false).unwrap();
        drop(encoder);
        let got: Vec<_> = packets.iter().map(|p| (p.time, p.keyframe, p.data.to_vec())).collect();
        assert_eq!(got, [(7, true, vec![1, 2, 3, 4]), (8, false, vec![1, 2, 3, 4])]);

        let (tx, pictures) = mpsc::channel();
        let mut decoder = Decoder::new(codec, None, move |p| drop(tx.send(p))).unwrap();
        decoder.decode(&got[0].2, 7).unwrap();
        let Output::Picture(picture) = pictures.recv().unwrap() else { panic!("no view to draw in") };
        assert_eq!(picture.pixels(), Some(&[1, 2, 3, 4][..]));
    }

    #[test]
    fn a_decoder_draws_in_a_view_and_keeps_it_open() {
        let codec = Codec::from_raw("test", &RAW).unwrap();
        let view = Arc::new(codec.open_view().unwrap().unwrap());
        assert!(view.platform_view().is_some());
        let (tx, output) = mpsc::channel();
        let mut decoder = Decoder::new(codec, Some(view.clone()), move |o| drop(tx.send(o))).unwrap();
        drop(view);
        assert_eq!(OPEN_VIEWS.load(Ordering::Relaxed), 1);
        decoder.decode(&[16, 9], 0).unwrap();
        assert!(matches!(output.recv().unwrap(), Output::Drawn { width: 16, height: 9 }));
        drop(decoder);
        assert_eq!(OPEN_VIEWS.load(Ordering::Relaxed), 0);

        let other = Codec::from_raw("viewer", &VIEWER).unwrap();
        assert!(other.open_view().unwrap().is_none());
        let view = codec.open_view().unwrap().map(Arc::new);
        assert!(Decoder::new(other, view, |_| {}).is_err());
    }

    #[test]
    fn failures_are_reported() {
        let codec = Codec::from_raw("test", &RAW).unwrap();
        let error = Encoder::new(codec, EncoderConfig { width: 640, ..CONFIG }, |_| {}).err().unwrap();
        assert!(error.to_string().contains("слишком широко"));
        let mut decoder = Decoder::new(codec, None, |_| {}).unwrap();
        assert!(decoder.decode(&[255], 0).unwrap_err().to_string().contains("не понимаю"));
        assert!(decoder.decode(&[1, 2, 3, 4], 0).is_ok());
    }

    #[test]
    fn the_last_allowed_plugin_that_fits_is_chosen() {
        LOADED.write().unwrap().extend([check("both", &RAW).unwrap(), check("viewer", &VIEWER).unwrap()]);
        let chosen = |folders: &[&str]| {
            let folders: Vec<_> = folders.iter().map(|f| (*f).to_owned()).collect();
            (Codec::for_encoding(&folders).map(Codec::plugin), Codec::for_decoding(&folders).map(Codec::plugin))
        };
        assert_eq!(chosen(&["both", "viewer"]), (Some("both"), Some("viewer")));
        assert_eq!(chosen(&["viewer", "both"]), (Some("both"), Some("both")));
        assert_eq!(chosen(&["viewer"]), (None, Some("viewer")));
        assert_eq!(chosen(&["other"]), (None, None));
    }
}
