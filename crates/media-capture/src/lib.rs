//! Screen capture through plugins: the client's side of `sleep_screen.h`.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::sync::{Mutex, PoisonError, RwLock};

use libloading::Library;
use sleep_media_video::Frame;
pub use sleep_plugin::host::PLUGIN_FILE;
use sleep_plugin::host::{ErrorBuffer, check_version};
pub use sleep_plugin::screen::fit;
use sleep_plugin::screen::{self, RawEvents, RawRequest, RawScreen};
use tracing::warn;

struct Plugin {
    folder: String,
    raw: &'static RawScreen,
}

/// Plugins stay loaded until the client exits.
static LOADED: RwLock<Vec<&'static Plugin>> = RwLock::new(vec![]);

/// Loads the plugin in `directory` into this process, which runs its code with
/// all of our rights. Returns whether it can capture the screen.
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
    // SAFETY: the types are those of sleep_screen.h, and what is returned
    // stays valid forever, as it requires.
    let raw = unsafe {
        let Ok(entry) = library.get::<screen::Entry>(screen::ENTRY.as_bytes()) else { return Ok(false) };
        entry().as_ref().ok_or("плагин ничего не описал")?
    };
    register(&mut loaded, folder, raw)?;
    Ok(true)
}

fn register(loaded: &mut Vec<&'static Plugin>, folder: &str, raw: &'static RawScreen) -> Result<(), String> {
    check_version(raw.abi_version)?;
    if raw.list.is_none() || raw.start.is_none() || raw.stop.is_none() {
        return Err("в плагине нет обязательных функций".into());
    }
    loaded.push(Box::leak(Box::new(Plugin { folder: folder.into(), raw })));
    Ok(())
}

/// Something a plugin can capture.
#[derive(Clone)]
pub struct Target {
    plugin: &'static Plugin,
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
    LOADED.read().unwrap_or_else(PoisonError::into_inner).iter().any(|p| folders.contains(&p.folder))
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
    let plugins: Vec<_> = LOADED.read().unwrap_or_else(PoisonError::into_inner).clone();
    let mut sources = vec![];
    for plugin in plugins.into_iter().filter(|p| folders.contains(&p.folder)) {
        let Some(list) = plugin.raw.list else { continue };
        let mut found: Vec<(String, String)> = vec![];
        let mut error = ErrorBuffer::default();
        let size = error.size();
        // SAFETY: valid arguments; `add` is used during the call only.
        if unsafe { list(add, (&raw mut found).cast(), error.pointer(), size) } != 0 {
            return Err(error.message());
        }
        sources.extend(found.into_iter().map(|(id, title)| Source { target: Target { plugin, id }, title }));
    }
    Ok(sources)
}

pub enum Event {
    Frame(Frame),
    /// Capture ended by itself, e.g. the window was closed.
    Ended(String),
}

struct Receiver {
    formats: Vec<u32>,
    on_event: Mutex<Box<dyn FnMut(Event) + Send>>,
}

/// A running capture; dropping it stops the plugin and waits for it.
pub struct Capture {
    plugin: &'static Plugin,
    capture: *mut c_void,
    receiver: *mut Receiver,
}

// SAFETY: the interface has no thread requirements, and the callback is
// behind a mutex.
unsafe impl Send for Capture {}

impl Capture {
    /// `on_event` runs on the plugin's threads. Frames fit into `limits` if
    /// the plugin does its job; the encoder scales those that do not. Their
    /// format is one of `formats`, best first: ask the
    /// [codec](sleep_media_video::Codec::formats).
    pub fn start(
        target: &Target,
        limits: (u32, u32),
        fps: u32,
        formats: &[u32],
        on_event: impl FnMut(Event) + Send + 'static,
    ) -> Result<Self, String> {
        let start = target.plugin.raw.start.ok_or("нет функции start")?;
        let id = CString::new(target.id.as_str()).map_err(|_| "непонятный источник")?;
        let receiver = Receiver { formats: formats.to_vec(), on_event: Mutex::new(Box::new(on_event)) };
        let receiver = Box::into_raw(Box::new(receiver));
        let events = RawEvents { context: receiver.cast(), frame, ended };
        let request = RawRequest {
            max_width: limits.0,
            max_height: limits.1,
            fps,
            format_count: formats.len() as u32,
            formats: formats.as_ptr(),
        };
        let mut error = ErrorBuffer::default();
        let size = error.size();
        // SAFETY: valid arguments; `receiver` lives until after `stop`.
        let capture = unsafe { start(id.as_ptr(), &request, &events, error.pointer(), size) };
        if capture.is_null() {
            // SAFETY: the plugin failed to start, so it sends nothing.
            drop(unsafe { Box::from_raw(receiver) });
            return Err(error.message());
        }
        Ok(Self { plugin: target.plugin, capture, receiver })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: after `stop` the plugin sends nothing, so the callback can go.
        unsafe {
            if let Some(stop) = self.plugin.raw.stop {
                stop(self.capture);
            }
            drop(Box::from_raw(self.receiver));
        }
    }
}

impl Receiver {
    fn send(&self, event: Event) {
        (self.on_event.lock().unwrap_or_else(PoisonError::into_inner))(event);
    }
}

unsafe extern "C" fn frame(context: *mut c_void, frame: *const screen::Frame) {
    // SAFETY: the plugin hands over a valid frame, and `context` is the
    // receiver of a capture that is not stopped yet.
    let (receiver, frame) = unsafe { (&*context.cast::<Receiver>(), Frame::from_raw(frame.read())) };
    match frame {
        Ok(frame) if receiver.formats.contains(&frame.kind()) => receiver.send(Event::Frame(frame)),
        Ok(_) => warn!("skipping a frame in a format nobody asked for"),
        Err(e) => warn!("skipping a frame: {e}"),
    }
}

unsafe extern "C" fn ended(context: *mut c_void, reason: *const c_char) {
    // SAFETY: `reason` is valid during the call, and `context` is as above.
    unsafe {
        let reason =
            if reason.is_null() { String::new() } else { CStr::from_ptr(reason).to_string_lossy().into_owned() };
        (*context.cast::<Receiver>()).send(Event::Ended(reason));
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;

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
        register(&mut LOADED.write().unwrap(), "test", &RAW).unwrap();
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
