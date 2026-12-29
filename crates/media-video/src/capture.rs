//! Screen capture through plugins: the client's side of `sleep_plugin.h`.

use std::ffi::{CStr, CString, c_char, c_void};

use sleep_plugin::host::{self, Callback};
use sleep_plugin::loader::{Plugin, loaded};
pub use sleep_plugin::screen::fit;
use sleep_plugin::screen::{self, RawEvents, RawRequest, RawScreen};
use tracing::warn;

use crate::Frame;

/// Something a plugin can capture.
#[derive(Clone)]
pub struct Target {
    plugin: &'static Plugin,
    raw: &'static RawScreen,
    id: String,
}

impl Target {
    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        &self.plugin.folder
    }
}

#[derive(Clone)]
pub struct Source {
    pub target: Target,
    pub title: String,
}

/// Whether one of these plugins, given by folder, can capture the screen.
pub fn available(folders: &[String]) -> bool {
    loaded(folders).iter().any(|p| p.exports.screen.is_some())
}

/// Everything these plugins can show. Slow, and may ask for permission.
pub fn sources(folders: &[String]) -> Result<Vec<Source>, String> {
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
    let mut sources = vec![];
    for plugin in loaded(folders) {
        let Some(raw) = plugin.exports.screen else { continue };
        let Some(list) = raw.list else { continue };
        let mut found: Vec<(String, String)> = vec![];
        // SAFETY: valid arguments; `add` is used during the call only.
        host::call(|error, size| unsafe { list(add, (&raw mut found).cast(), error, size) })?;
        sources.extend(found.into_iter().map(|(id, title)| Source { target: Target { plugin, raw, id }, title }));
    }
    Ok(sources)
}

pub enum Event {
    Frame(Frame),
    /// Capture ended by itself, e.g. the window was closed.
    Ended(String),
}

/// A running capture; dropping it stops the plugin and waits for it.
pub struct Capture {
    raw: &'static RawScreen,
    capture: *mut c_void,
    /// Outlives the capture, which `drop` stops first.
    _on_event: Callback<Event>,
}

// SAFETY: the interface has no thread requirements.
unsafe impl Send for Capture {}

impl Capture {
    /// `on_event` runs on the plugin's threads. Frames fit into `limits` if
    /// the plugin does its job; the encoder scales those that do not. Their
    /// format is one of `formats`, best first: ask the
    /// [codec](crate::Codec::formats).
    pub fn start(
        target: &Target,
        limits: (u32, u32),
        fps: u32,
        formats: &[u32],
        mut on_event: impl FnMut(Event) + Send + 'static,
    ) -> Result<Self, String> {
        let start = target.raw.start.ok_or("нет функции start")?;
        let id = CString::new(target.id.as_str()).map_err(|_| "непонятный источник")?;
        let wanted = formats.to_vec();
        let on_event = Callback::new(move |event| match event {
            Event::Frame(f) if !wanted.contains(&f.kind()) => warn!("skipping a frame in a format nobody asked for"),
            event => on_event(event),
        });
        let events = RawEvents { context: on_event.context(), frame, ended };
        let request = RawRequest {
            max_width: limits.0,
            max_height: limits.1,
            fps,
            format_count: formats.len() as u32,
            formats: formats.as_ptr(),
        };
        // SAFETY: valid arguments; `on_event` lives until after `stop`.
        let capture = host::open(|error, size| unsafe { start(id.as_ptr(), &request, &events, error, size) })?;
        Ok(Self { raw: target.raw, capture, _on_event: on_event })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(stop) = self.raw.stop {
            // SAFETY: a running capture that is not used again.
            unsafe { stop(self.capture) }
        }
    }
}

unsafe extern "C" fn frame(context: *mut c_void, frame: *const screen::Frame) {
    // SAFETY: the plugin hands over a valid frame, and `context` is the
    // callback of a capture that is not stopped yet.
    unsafe {
        match Frame::from_raw(frame.read()) {
            Ok(frame) => Callback::send(context, Event::Frame(frame)),
            Err(e) => warn!("skipping a frame: {e}"),
        }
    }
}

unsafe extern "C" fn ended(context: *mut c_void, reason: *const c_char) {
    // SAFETY: `reason` is valid during the call, and `context` is as above.
    unsafe {
        let reason =
            if reason.is_null() { String::new() } else { CStr::from_ptr(reason).to_string_lossy().into_owned() };
        Callback::send(context, Event::Ended(reason));
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

    use sleep_plugin::loader::Exports;
    use sleep_plugin::screen::{Describe, Request, Screen, Sink, export};

    use super::*;

    static STOPPED: AtomicU32 = AtomicU32::new(0);

    struct Test;
    impl Describe for Test {
        const SCREEN: Screen = Screen {
            sources: || {
                let source = |id: &str| screen::Source { id: id.into(), title: format!("Окно {id}") };
                Ok(vec![source("good"), source("bad"), source("panics")])
            },
            start,
        };
    }
    static RAW: RawScreen = export::<Test>();

    struct Running(Sink);
    impl Drop for Running {
        fn drop(&mut self) {
            STOPPED.fetch_add(1, Ordering::Relaxed);
            // Too late: must not reach the client.
            self.0.ended("поздно");
        }
    }

    fn start(request: Request, sink: Sink) -> Result<Box<dyn Any + Send>, String> {
        match request.source.as_str() {
            "good" => {
                assert_eq!((request.max_width, request.max_height, request.fps), (640, 360, 30));
                assert_eq!(request.choose(&[screen::BGRA]), Ok(screen::BGRA));
                // Not what was asked for: must not reach the client.
                let mut unknown = screen::Frame::bgra(2, 1, 8, vec![0; 8]);
                unknown.kind = 7;
                sink.frame(unknown);
                sink.frame(screen::Frame::bgra(2, 1, 8, (1..=8).collect()));
                sink.ended("окно закрыто");
                Ok(Box::new(Running(sink)))
            }
            "bad" => Err("нет доступа".into()),
            _ => panic!("expected in this test"),
        }
    }

    #[test]
    fn frames_cross_the_interface_and_stop_with_the_capture() {
        let exports = Exports { screen: Some(&RAW), ..Exports::default() };
        sleep_plugin::loader::add(Plugin::new(Path::new("test"), exports).unwrap());
        let allowed = ["test".to_owned()];
        assert!(available(&allowed) && !available(&[]));
        assert!(sources(&[]).unwrap().is_empty());
        let list = sources(&allowed).unwrap();
        assert_eq!(list[0].title, "Окно good");
        assert_eq!(list[0].target.plugin(), "test");

        let (tx, events) = mpsc::channel();
        let capture =
            Capture::start(&list[0].target, (640, 360), 30, &[screen::BGRA], move |e| drop(tx.send(e))).unwrap();
        let Event::Frame(frame) = events.recv().unwrap() else { panic!("no frame") };
        assert!(matches!(events.recv().unwrap(), Event::Ended(e) if e == "окно закрыто"));
        drop(capture);
        assert_eq!(STOPPED.load(Ordering::Relaxed), 1);
        assert!(events.recv().is_err());
        // A frame outlives its capture.
        assert_eq!(frame.pixels(), Some(&[1, 2, 3, 4, 5, 6, 7, 8][..]));

        let fail = |n: usize| Capture::start(&list[n].target, (640, 360), 30, &[screen::BGRA], |_| {}).err().unwrap();
        assert_eq!(fail(1), "нет доступа");
        assert!(fail(2).contains("паника"));
    }
}
