//! Showing the user's screen, and watching those of others: the client's side of
//! `sleep_plugin.h`.
//!
//! All of it is done by plugins; without them there is no video. One captures and
//! encodes a [`Source`], another may decode what arrives. That one draws the
//! pictures itself, in a view that is part of the client's window, or hands them
//! over in memory where that is not possible.

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::NonNull;
use std::sync::Arc;

use sleep_plugin::host::{self, Callback};
use sleep_plugin::loader::{InUse, Plugin, loaded};
use sleep_plugin::video::{RawPacket, RawPicture, RawShareEvents, RawShareRequest, RawVideo, RawWatchEvents};
use tracing::warn;

fn missing() -> String {
    "в плагине нет обязательных функций".into()
}

// ---- sharing ----

/// A screen or a window that a plugin can show.
#[derive(Clone)]
pub struct Source {
    plugin: &'static Plugin,
    raw: &'static RawVideo,
    id: String,
    pub title: String,
}

impl Source {
    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        &self.plugin.folder
    }
}

/// Whether one of these plugins, given by folder, can show the user's screen.
pub fn can_share(folders: &[String]) -> bool {
    loaded(folders).iter().any(|p| p.exports.video.is_some_and(RawVideo::shares))
}

/// Everything these plugins can show, and what went wrong with those that cannot
/// tell. Slow, and may ask for permission.
pub fn sources(folders: &[String]) -> (Vec<Source>, Vec<String>) {
    unsafe extern "C" fn add(context: *mut c_void, id: *const c_char, title: *const c_char) {
        if id.is_null() || title.is_null() {
            return;
        }
        // SAFETY: `context` is the list below; the texts are valid now.
        unsafe {
            let text = |s| CStr::from_ptr(s).to_string_lossy().into_owned();
            (*context.cast::<Vec<(String, String)>>()).push((text(id), text(title)));
        }
    }
    let (mut sources, mut failed) = (vec![], vec![]);
    for plugin in loaded(folders) {
        let Some(raw) = plugin.exports.video else { continue };
        let Some(list) = raw.list else { continue };
        let mut found: Vec<(String, String)> = vec![];
        let _in_use = InUse::new(&plugin.folder);
        // SAFETY: valid arguments; `add` is used during the call only.
        match host::call(|error, size| unsafe { list(add, (&raw mut found).cast(), error, size) }) {
            Ok(()) => sources.extend(found.into_iter().map(|(id, title)| Source { plugin, raw, id, title })),
            Err(e) => failed.push(format!("{}: {e}", plugin.folder)),
        }
    }
    (sources, failed)
}

#[derive(Debug, Clone, Copy)]
pub struct Request {
    /// The stream fits into this width and height.
    pub limits: (u32, u32),
    pub fps: u32,
    /// Bits per second the network takes at first.
    pub bitrate: u32,
}

#[derive(Debug)]
pub enum ShareEvent {
    /// The stream has this size from now on, and would use this many bits per
    /// second at most.
    Format { width: u32, height: u32, bitrate: u32 },
    /// An access unit; the time is on a 90 kHz clock.
    Packet { time: u64, keyframe: bool, data: Arc<[u8]> },
    /// It ended by itself, e.g. the window was closed.
    Ended(String),
}

/// A source that is being captured and encoded. Dropping it stops the plugin and
/// waits for it.
pub struct Share {
    source: Source,
    share: *mut c_void,
    /// Outlives the share, which `drop` stops first.
    _on_event: Callback<ShareEvent>,
    _in_use: InUse,
}

// SAFETY: the interface has no thread requirements, and `&mut self` serialises
// our calls.
unsafe impl Send for Share {}

impl Share {
    /// `on_event` runs on the plugin's threads.
    pub fn start(
        source: &Source,
        Request { limits: (max_width, max_height), fps, bitrate }: Request,
        on_event: impl FnMut(ShareEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let start = source.raw.share.ok_or_else(missing)?;
        let id = CString::new(source.id.as_str()).map_err(|_| "непонятный источник")?;
        let on_event = Callback::new(on_event);
        let in_use = InUse::new(source.plugin());
        let events = RawShareEvents { context: on_event.context(), format, packet, ended };
        let request = RawShareRequest { max_width, max_height, fps, bitrate };
        // SAFETY: valid arguments; `on_event` lives until after `stop`.
        let share = host::open(|error, size| unsafe { start(id.as_ptr(), &request, &events, error, size) })?;
        Ok(Self { source: source.clone(), share, _on_event: on_event, _in_use: in_use })
    }

    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        self.source.plugin()
    }

    /// The network takes this many bits per second now.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        if let Some(set) = self.source.raw.set_bitrate {
            // SAFETY: a running share.
            unsafe { set(self.share, bitrate) }
        }
    }

    pub fn request_keyframe(&mut self) {
        if let Some(request) = self.source.raw.request_keyframe {
            // SAFETY: a running share.
            unsafe { request(self.share) }
        }
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        if let Some(stop) = self.source.raw.stop {
            // SAFETY: a running share that is not used again.
            unsafe { stop(self.share) }
        }
    }
}

unsafe extern "C" fn format(context: *mut c_void, width: u32, height: u32, bitrate: u32) {
    // SAFETY: `context` is the callback of a share that is not stopped yet.
    unsafe { Callback::send(context, ShareEvent::Format { width, height, bitrate }) }
}

unsafe extern "C" fn packet(context: *mut c_void, packet: *const RawPacket) {
    // SAFETY: as above, and the packet is valid during the call.
    unsafe {
        let RawPacket { time, keyframe, size, data } = packet.read();
        if data.is_null() || size == 0 {
            return;
        }
        let data = std::slice::from_raw_parts(data, size as usize).into();
        Callback::send(context, ShareEvent::Packet { time, keyframe: keyframe != 0, data });
    }
}

unsafe extern "C" fn ended(context: *mut c_void, reason: *const c_char) {
    // SAFETY: as above; `reason` is valid during the call.
    unsafe {
        let reason =
            if reason.is_null() { String::new() } else { CStr::from_ptr(reason).to_string_lossy().into_owned() };
        Callback::send(context, ShareEvent::Ended(reason));
    }
}

// ---- watching ----

/// A decoded picture: rows of 8-bit BGRA without gaps.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// What a viewer reports.
pub enum Shown {
    /// For the client to draw.
    Picture(Picture),
    /// The view shows pictures of this size from now on.
    Drawn { width: u32, height: u32 },
}

/// A plugin that can show what others share.
#[derive(Clone, Copy)]
pub struct Watcher {
    plugin: &'static Plugin,
    raw: &'static RawVideo,
}

impl Watcher {
    /// Of these plugins, given by folder in the order they were switched on, the
    /// last one that fits: what the user has just added is what they want.
    pub fn find(folders: &[String]) -> Option<Self> {
        loaded(folders).into_iter().rev().find_map(Self::of)
    }

    pub fn of(plugin: &'static Plugin) -> Option<Self> {
        Some(Self { plugin, raw: plugin.exports.video.filter(|v| v.watches())? })
    }

    /// Folder name of the plugin.
    pub fn plugin(self) -> &'static str {
        &self.plugin.folder
    }

    /// Main thread only. If `native` is set, the viewer may have a
    /// [view](Viewer::view) of its own; otherwise it sends pictures. `on_shown`
    /// runs on any thread.
    pub fn open(self, native: bool, on_shown: impl FnMut(Shown) + Send + 'static) -> Result<Viewer, String> {
        let watch = self.raw.watch.ok_or_else(missing)?;
        let on_shown = Callback::new(on_shown);
        let in_use = InUse::new(self.plugin());
        let events = RawWatchEvents { context: on_shown.context(), picture, drawn };
        let mut view = std::ptr::null_mut();
        let wanted = if native { &raw mut view } else { std::ptr::null_mut() };
        // SAFETY: valid arguments, on the main thread; `on_shown` lives until the
        // viewer is closed.
        let viewer = host::open(|error, size| unsafe { watch(&events, wanted, error, size) })?;
        Ok(Viewer { watcher: self, viewer, view, _on_shown: on_shown, _in_use: in_use })
    }
}

/// Shows one stream. Can be dropped on any thread.
pub struct Viewer {
    watcher: Watcher,
    viewer: *mut c_void,
    view: *mut c_void,
    /// Outlives the viewer, which `drop` closes first.
    _on_shown: Callback<Shown>,
    _in_use: InUse,
}

// SAFETY: as for `Share`. The view is only handed out, for the main thread.
unsafe impl Send for Viewer {}

impl Viewer {
    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        self.watcher.plugin()
    }

    /// What the system's windows are made of, for GPUI's `NativeView`. Without it
    /// the viewer sends pictures.
    pub fn view(&self) -> Option<NonNull<c_void>> {
        NonNull::new(self.view)
    }

    /// Takes one access unit. After an error, resume with a keyframe.
    pub fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String> {
        let decode = self.watcher.raw.decode.ok_or_else(missing)?;
        // SAFETY: a live viewer and valid arguments.
        host::call(|error, size| unsafe { decode(self.viewer, data.as_ptr(), data.len() as u32, time, error, size) })
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        if let Some(close) = self.watcher.raw.close {
            // SAFETY: a live viewer that is not used again.
            unsafe { close(self.viewer) }
        }
    }
}

unsafe extern "C" fn picture(context: *mut c_void, picture: *const RawPicture) {
    // SAFETY: `context` is ours, and the picture is valid during the call.
    unsafe {
        let RawPicture { width, height, stride, data } = picture.read();
        let (row, stride) = (width as usize * 4, stride as usize);
        if data.is_null() || width == 0 || height == 0 || stride < row {
            return warn!("skipping a picture of an impossible size");
        }
        let rows = std::slice::from_raw_parts(data, stride * height as usize);
        let data =
            if stride == row { rows.to_vec() } else { rows.chunks(stride).flat_map(|r| &r[..row]).copied().collect() };
        Callback::send(context, Shown::Picture(Picture { width, height, data }));
    }
}

unsafe extern "C" fn drawn(context: *mut c_void, width: u32, height: u32) {
    // SAFETY: `context` is ours.
    unsafe { Callback::send(context, Shown::Drawn { width, height }) }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use sleep_plugin::loader::{self, Exports};
    use sleep_plugin::sharing::{Encoder, EncoderConfig, Encoding, Frames, OnPacket};
    use sleep_plugin::video::{self, Describe, Pictures, Sharing, Sink, Video, export};

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// "Captures" single bytes, and encodes them together with the bitrate.
    struct Test;
    impl Describe for Test {
        const VIDEO: Video = Video {
            sharing: Some(Sharing {
                sources: || {
                    let source = |id: &str| video::Source { id: id.into(), title: format!("Окно {id}") };
                    Ok(["good", "wide", "bad", "panics"].map(source).into())
                },
                start,
            }),
            watch: Some(|native, pictures| Ok(Box::new(TestViewer(native, pictures)))),
        };
    }
    static BOTH: RawVideo = export::<Test>();

    /// Somebody's faster viewer.
    struct Faster;
    impl Describe for Faster {
        const VIDEO: Video = Video { sharing: None, watch: Test::VIDEO.watch };
    }
    static FASTER: RawVideo = export::<Faster>();

    /// Has no permission to capture.
    struct Refusing;
    impl Describe for Refusing {
        const VIDEO: Video =
            Video { sharing: Some(Sharing { sources: || Err("нет доступа".into()), start }), watch: None };
    }
    static REFUSING: RawVideo = export::<Refusing>();

    static STOPPED: AtomicU32 = AtomicU32::new(0);

    /// Goes on capturing, but nothing changes.
    struct TestCapture {
        sink: Sink,
        _frames: Frames<u8>,
    }
    impl Drop for TestCapture {
        fn drop(&mut self) {
            STOPPED.fetch_add(1, Ordering::Relaxed);
            // Too late: must not reach the client.
            self.sink.ended("поздно");
        }
    }

    fn start(request: video::Request, sink: Sink) -> Result<Box<dyn video::Share>, String> {
        let size = match request.source.as_str() {
            "good" => (1280, 720),
            "wide" => (30_000, 100),
            "bad" => return Err("нет доступа".into()),
            _ => panic!("expected in this test"),
        };
        let (encoding, frames) = Encoding::start(&request, sink.clone(), TestEncoder::open)?;
        frames.send(7, size);
        Ok(Box::new(encoding.fed_by(TestCapture { sink, _frames: frames })))
    }

    struct TestEncoder(EncoderConfig, OnPacket);
    impl TestEncoder {
        fn open(config: EncoderConfig, packets: OnPacket) -> Result<Self, String> {
            if config.height < 100 { Err("слишком узко".into()) } else { Ok(Self(config, packets)) }
        }
    }
    impl Encoder for TestEncoder {
        type Frame = u8;
        fn encode(&mut self, frame: &u8, time: u64, keyframe: bool) -> Result<(), String> {
            let megabits = (self.0.bitrate / 1_000_000) as u8;
            (self.1)(time, keyframe, &[*frame, megabits]);
            Ok(())
        }
        fn set_bitrate(&mut self, bitrate: u32) {
            self.0.bitrate = bitrate;
        }
    }

    /// Shows the bytes of a packet as pixels. Refuses data that starts with 255.
    struct TestViewer(bool, Pictures);
    impl video::Viewer for TestViewer {
        fn decode(&mut self, data: &[u8], _: u64) -> Result<(), String> {
            match (data, self.0) {
                ([255, ..], _) => return Err("не понимаю".into()),
                ([width, height, ..], true) => self.1.drawn((*width).into(), (*height).into()),
                // Two rows of one pixel, with a gap after each.
                _ => self.1.send(1, 2, 8, data),
            }
            Ok(())
        }
        fn view(&self) -> *mut c_void {
            if self.0 { NonNull::<u8>::dangling().as_ptr().cast() } else { std::ptr::null_mut() }
        }
    }
    impl Drop for TestViewer {
        fn drop(&mut self) {
            self.1.drawn(6, 6);
        }
    }

    fn plugin(name: &str, raw: &'static RawVideo) -> &'static Plugin {
        Plugin::new(Path::new(name), Exports { video: Some(raw), ..Exports::default() }).unwrap()
    }

    const REQUEST: Request = Request { limits: (640, 360), fps: 60, bitrate: 1_000_000 };

    #[test]
    fn a_share_lasts_until_it_is_stopped() {
        loader::add(plugin("sharing", &BOTH));
        let allowed = ["sharing".to_owned()];
        assert!(can_share(&allowed) && !can_share(&[]));
        assert!(sources(&[]).0.is_empty());
        // One that fails does not hide what the others have.
        loader::add(plugin("refusing", &REFUSING));
        let (list, failed) = sources(&["refusing".to_owned(), "sharing".to_owned()]);
        assert_eq!((list.len(), failed), (4, vec!["refusing: нет доступа".to_owned()]));
        assert_eq!(list[0].title, "Окно good");

        let (tx, events) = mpsc::channel();
        let mut share = Share::start(&list[0], REQUEST, move |e| drop(tx.send(e))).unwrap();
        assert_eq!(share.plugin(), "sharing");
        let ShareEvent::Format { width: 640, height: 360, bitrate: 1_000_000 } = events.recv_timeout(WAIT).unwrap()
        else {
            panic!("no format")
        };
        let next = || match events.recv_timeout(WAIT) {
            Ok(ShareEvent::Packet { keyframe, data, .. }) => (keyframe, data.to_vec()),
            other => panic!("no packet: {other:?}"),
        };
        assert_eq!(next(), (true, vec![7, 1]));
        // The picture stands still: refined some times, then silence.
        let refined = std::iter::from_fn(|| events.recv_timeout(Duration::from_millis(500)).ok()).count();
        assert_eq!(refined, 10);
        // More bits than the picture needs are not used; fewer than are of any use, neither.
        share.set_bitrate(0);
        share.request_keyframe();
        assert_eq!(next(), (true, vec![7, 0]));
        share.set_bitrate(90_000_000);
        std::thread::sleep(Duration::from_millis(150));
        share.request_keyframe();
        assert_eq!(next(), (true, vec![7, 1]));
        drop(share);
        assert_eq!(STOPPED.load(Ordering::Relaxed), 1);
        assert!(events.recv().is_err());

        // The encoder fails after the start.
        let (tx, events) = mpsc::channel();
        let share = Share::start(&list[1], REQUEST, move |e| drop(tx.send(e))).unwrap();
        assert!(matches!(events.recv_timeout(WAIT).unwrap(), ShareEvent::Format { .. }));
        assert!(matches!(events.recv_timeout(WAIT).unwrap(), ShareEvent::Ended(e) if e == "слишком узко"));
        drop(share);

        let fail = |n: usize| Share::start(&list[n], REQUEST, |_| {}).err().unwrap();
        assert_eq!(fail(2), "нет доступа");
        assert!(fail(3).contains("паника"));
    }

    #[test]
    fn a_viewer_draws_itself_or_sends_pictures() {
        let watcher = Watcher::of(plugin("watching", &BOTH)).unwrap();
        let open = |native| {
            let (tx, shown) = mpsc::channel();
            (watcher.open(native, move |s| drop(tx.send(s))).unwrap(), shown)
        };
        let (mut viewer, shown) = open(true);
        assert!(viewer.view().is_some());
        viewer.decode(&[16, 9], 0).unwrap();
        drop(viewer);
        // What it said while it was being closed is not among them.
        assert!(matches!(shown.iter().collect::<Vec<_>>()[..], [Shown::Drawn { width: 16, height: 9 }]));

        let (mut viewer, shown) = open(false);
        assert!(viewer.view().is_none());
        assert_eq!(viewer.decode(&[255], 0), Err("не понимаю".into()));
        viewer.decode(&[1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0], 0).unwrap();
        let Shown::Picture(picture) = shown.recv().unwrap() else { panic!("no view to draw in") };
        assert_eq!((picture.width, picture.height, picture.data), (1, 2, vec![1, 2, 3, 4, 5, 6, 7, 8]));
        // Cut off: stopped before the client reads beyond the end.
        assert!(viewer.decode(&[1, 2, 3], 0).unwrap_err().contains("паника"));
    }

    #[test]
    fn the_last_allowed_plugin_that_fits_is_chosen() {
        for (name, raw) in [("both", &BOTH), ("faster", &FASTER)] {
            loader::add(plugin(name, raw));
        }
        let chosen = |folders: &[&str]| {
            let folders: Vec<_> = folders.iter().map(|f| (*f).to_owned()).collect();
            (can_share(&folders), Watcher::find(&folders).map(Watcher::plugin))
        };
        assert_eq!(chosen(&["both", "faster"]), (true, Some("faster")));
        assert_eq!(chosen(&["faster", "both"]), (true, Some("both")));
        assert_eq!(chosen(&["faster"]), (false, Some("faster")));
        assert_eq!(chosen(&["other"]), (false, None));
    }
}
