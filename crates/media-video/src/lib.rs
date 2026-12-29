//! Showing the user's screen, and watching those of others: the client's side of
//! [`sleep_plugin::video`].
//!
//! All of it is done by plugins; without them there is no video. One lets the user
//! choose in its [`Panel`], captures and encodes, another may decode what arrives. That one draws the
//! pictures itself, in a view that is part of the client's window, or hands them
//! over in memory where that is not possible. The [sound](Listener) that goes with a
//! screen is captured apart from it, by the same plugin.

mod panel;
mod sound;

use std::ffi::c_void;
use std::ptr::NonNull;

pub use panel::{Panel, PanelEvent, Sharer, Stream};
use sleep_plugin::events;
use sleep_plugin::loader::{InUse, Plugin, loaded};
pub use sleep_plugin::panel::Values;
use sleep_plugin::video::{self, Pictures, Sink, Watch};
pub use sleep_plugin::video::{Picture, Request, ShareEvent, Shown};
pub use sound::{App, Listen, Listener, Listening, Sounds};

// ---- sharing ----

/// Something of a plugin's that reports events. Dropping it silences these, and
/// then waits for the plugin to drop its part.
struct Running<T: ?Sized, E> {
    plugin: &'static Plugin,
    /// Both are `None` only while it is dropped.
    inner: Option<Box<T>>,
    listener: Option<events::Listener<E>>,
    /// Goes after `drop` has dropped the others.
    _in_use: InUse,
}

impl<T: ?Sized, E> Running<T, E> {
    fn start(
        plugin: &'static Plugin,
        on_event: impl FnMut(E) + Send + 'static,
        start: impl FnOnce(&events::Listener<E>) -> Result<Box<T>, String>,
    ) -> Result<Self, String> {
        // In this order: the last one is dropped first if it does not start.
        let in_use = InUse::new(&plugin.folder);
        let listener = events::Listener::new(on_event);
        let inner = plugin.run(|| start(&listener))?;
        Ok(Self { plugin, inner: Some(inner), listener: Some(listener), _in_use: in_use })
    }

    fn call<R>(&mut self, call: impl FnOnce(&mut T) -> Result<R, String>) -> Result<R, String> {
        let inner = self.inner.as_mut().ok_or("уже закрыто")?;
        self.plugin.run(|| call(inner))
    }

    /// For what cannot fail.
    fn tell(&mut self, tell: impl FnOnce(&mut T)) {
        if let Some(inner) = &mut self.inner {
            self.plugin.tell(|| tell(inner));
        }
    }
}

impl<T: ?Sized, E> Drop for Running<T, E> {
    fn drop(&mut self) {
        drop(self.listener.take());
        let inner = self.inner.take();
        self.plugin.tell(|| drop(inner));
    }
}

/// A stream that is being captured and encoded. Dropping it stops the plugin and
/// waits for it.
pub struct Share(Running<dyn video::Share, ShareEvent>);

impl Share {
    /// `bitrate` is what the network takes at first. `on_event` runs on the plugin's
    /// threads.
    pub fn start(
        stream: &Stream,
        bitrate: u32,
        on_event: impl FnMut(ShareEvent) + Send + 'static,
    ) -> Result<Self, String> {
        let (start, request) = (stream.sharing.start, stream.request.clone());
        Running::start(stream.plugin, on_event, |l| start(request, bitrate, Sink::new(l.events()))).map(Self)
    }

    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        &self.0.plugin.folder
    }

    /// The network takes this many bits per second now.
    pub fn set_bitrate(&mut self, bitrate: u32) {
        self.0.tell(|share| share.set_bitrate(bitrate));
    }

    pub fn request_keyframe(&mut self) {
        self.0.tell(|share| share.request_keyframe());
    }
}

// ---- watching ----

/// A plugin that can show what others share.
#[derive(Clone, Copy)]
pub struct Watcher {
    plugin: &'static Plugin,
    watch: Watch,
}

impl Watcher {
    /// Of these plugins, given by folder in the order they were switched on, the
    /// last one that fits: what the user has just added is what they want.
    pub fn find(folders: &[String]) -> Option<Self> {
        loaded(folders).into_iter().rev().find_map(Self::of)
    }

    pub fn of(plugin: &'static Plugin) -> Option<Self> {
        Some(Self { plugin, watch: plugin.exports.video?.watch? })
    }

    /// Folder name of the plugin.
    pub fn plugin(self) -> &'static str {
        &self.plugin.folder
    }

    /// Main thread only. If `native` is set, the viewer may have a
    /// [view](Viewer::view) of its own; otherwise it sends pictures. `on_shown`
    /// runs on any thread.
    pub fn open(self, native: bool, on_shown: impl FnMut(Shown) + Send + 'static) -> Result<Viewer, String> {
        let watch = |listener: &events::Listener<Shown>| (self.watch)(native, Pictures::new(listener.events()));
        let mut viewer = Running::start(self.plugin, on_shown, watch)?;
        let view = if native { viewer.call(|v| Ok(v.view()))? } else { std::ptr::null_mut() };
        Ok(Viewer { viewer, view })
    }
}

/// Shows one stream. Can be dropped on any thread.
pub struct Viewer {
    viewer: Running<dyn video::Viewer, Shown>,
    view: *mut c_void,
}

// SAFETY: everything else is `Send`, and the view is only handed out, for the
// main thread.
unsafe impl Send for Viewer {}

impl Viewer {
    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        &self.viewer.plugin.folder
    }

    /// What the system's windows are made of, for GPUI's `NativeView`. Without it
    /// the viewer sends pictures.
    pub fn view(&self) -> Option<NonNull<c_void>> {
        NonNull::new(self.view)
    }

    /// Takes one access unit. After an error, resume with a keyframe.
    pub fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String> {
        self.viewer.call(|v| v.decode(data, time))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use sleep_plugin::export::Exports;
    use sleep_plugin::loader;
    use sleep_plugin::panel::{self, Panel as _};
    use sleep_plugin::ui::{Input, View, text};
    use sleep_plugin::video::{Sharing, Video};
    use sleep_plugin_kit::sharing::{Encoder, EncoderConfig, Encoding, Frames, OnPacket};

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// "Captures" single bytes, and encodes them together with the bitrate.
    const BOTH: Video = Video {
        sharing: Some(Sharing { panel: |values, _| Ok(Box::new(TestPanel(values.clone()))), start }),
        watch: Some(|native, pictures| Ok(Box::new(TestViewer(native, pictures)))),
    };

    /// Somebody's faster viewer.
    const FASTER: Video = Video { sharing: None, ..BOTH };

    const REFUSING: Video =
        Video { sharing: Some(Sharing { panel: |_, _| Err("нет доступа".into()), start }), watch: None };

    /// Shows the source that was clicked last, and remembers it.
    struct TestPanel(Values);
    impl panel::Panel for TestPanel {
        fn view(&self) -> Vec<View> {
            vec![text(self.0.get("source").cloned().unwrap_or_default())]
        }
        fn input(&mut self, id: &str, input: Input) {
            assert!(input == Input::Click, "expected in this test");
            self.0.insert("source".into(), id.into());
        }
        fn request(&self) -> Option<Request> {
            let source = self.0.get("source")?.clone();
            let options = Values::new();
            Some(Request { source, max_width: 640, max_height: 360, fps: 60, adaptive: true, options })
        }
        fn values(&self) -> Values {
            self.0.clone()
        }
    }

    fn stream(plugin: &'static Plugin, source: &str) -> Stream {
        let values = Values::from([("source".into(), source.into())]);
        let request = TestPanel(values).request().unwrap();
        Stream::new(plugin, request, Sounds::new()).unwrap()
    }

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

    fn start(request: Request, bitrate: u32, sink: Sink) -> Result<Box<dyn video::Share>, String> {
        let size = match request.source.as_str() {
            "good" => (1280, 720),
            "wide" => (30_000, 100),
            "bad" => return Err("нет доступа".into()),
            _ => panic!("expected in this test"),
        };
        let (encoding, frames) = Encoding::start(&request, bitrate, sink.clone(), TestEncoder::open)?;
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
        fn set_rate(&mut self, bitrate: u32, _: u32) {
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

    fn plugin(name: &str, video: Video) -> &'static Plugin {
        Plugin::new(Path::new(name), Exports { video: Some(video), ..Exports::NONE }).unwrap()
    }

    const BITRATE: u32 = 1_000_000;

    #[test]
    fn a_panel_answers_every_input_until_it_fails() {
        let open = |plugin, values| {
            let (tx, events) = mpsc::channel();
            let panel = Sharer::of(plugin).unwrap().open(values, None, move |e| drop(tx.send(e)));
            let next = move || match events.recv_timeout(WAIT) {
                Ok(PanelEvent::Shown { views, stream, values, .. }) => {
                    Ok((views[0].label().unwrap().to_owned(), stream.map(|s| s.request.source), values))
                }
                Ok(PanelEvent::Failed(e)) => Err(e),
                Err(e) => panic!("no answer: {e}"),
            };
            (panel, next)
        };
        let both = plugin("panel", BOTH);
        let (panel, next) = open(both, Values::new());
        assert_eq!(next(), Ok((String::new(), None, Values::new())));
        panel.input("good", Input::Click);
        let (title, source, values) = next().unwrap();
        assert_eq!((title.as_str(), source.as_deref()), ("good", Some("good")));
        // The next one starts with what this one has remembered.
        assert_eq!(open(both, values).1().unwrap().0, "good");
        panel.input("good", Input::Value(1.0));
        assert!(next().unwrap_err().contains("паника"));

        assert_eq!(open(plugin("refusing", REFUSING), Values::new()).1(), Err("нет доступа".into()));
    }

    #[test]
    fn a_share_lasts_until_it_is_stopped() {
        let sharing = plugin("sharing", BOTH);
        let (tx, events) = mpsc::channel();
        let mut share = Share::start(&stream(sharing, "good"), BITRATE, move |e| drop(tx.send(e))).unwrap();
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
        let share = Share::start(&stream(sharing, "wide"), BITRATE, move |e| drop(tx.send(e))).unwrap();
        assert!(matches!(events.recv_timeout(WAIT).unwrap(), ShareEvent::Format { .. }));
        assert!(matches!(events.recv_timeout(WAIT).unwrap(), ShareEvent::Ended(e) if e == "слишком узко"));
        drop(share);

        let fail = |source| Share::start(&stream(sharing, source), BITRATE, |_| {}).err().unwrap();
        assert_eq!(fail("bad"), "нет доступа");
        assert!(fail("panics").contains("паника"));
    }

    #[test]
    fn a_viewer_draws_itself_or_sends_pictures() {
        let watcher = Watcher::of(plugin("watching", BOTH)).unwrap();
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
        for (name, video) in [("both", BOTH), ("faster", FASTER)] {
            loader::add(plugin(name, video));
        }
        let chosen = |folders: &[&str]| {
            let folders: Vec<_> = folders.iter().map(|f| (*f).to_owned()).collect();
            (!Sharer::all(&folders).is_empty(), Watcher::find(&folders).map(Watcher::plugin))
        };
        assert_eq!(chosen(&["both", "faster"]), (true, Some("faster")));
        assert_eq!(chosen(&["faster", "both"]), (true, Some("both")));
        assert_eq!(chosen(&["faster"]), (false, Some("faster")));
        assert_eq!(chosen(&["other"]), (false, None));
    }
}
