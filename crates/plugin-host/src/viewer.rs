//! Watching what others stream. A plugin draws the pictures itself, in a view that is part
//! of the client's window, or hands them over in memory where that is not possible.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::NonNull;

use sleep_plugin::events;
use sleep_plugin::stream::{self, Action, Pictures, Watch};
pub use sleep_plugin::stream::{Picture, Shown};
use sleep_plugin::{Action as Any, Client};

use crate::loader::{Owned, Plugin};

/// A plugin that can show what others stream.
#[derive(Clone, Copy)]
pub struct Watcher {
    plugin: &'static Plugin,
    watch: Watch,
}

impl Watcher {
    pub fn new(plugin: &'static Plugin, watch: Watch) -> Self {
        Self { plugin, watch }
    }

    /// What the plugin offers as soon as it is switched on, for tests and examples: it is
    /// switched off again at once.
    pub fn of(plugin: &'static Plugin) -> Option<Self> {
        let (tx, actions) = std::sync::mpsc::channel();
        let listener = events::Listener::new(move |action| drop(tx.send(action)));
        let client = Client::new(listener.events(), plugin.directory.clone(), PathBuf::new());
        drop(Owned::new(plugin, || (plugin.exports.open)(client)).ok()?);
        actions.try_iter().find_map(|a| match a {
            Any::Stream(Action::Watch(watch)) => Some(Self::new(plugin, watch)),
            _ => None,
        })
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
        let listener = events::Listener::new(on_shown);
        let mut viewer = Owned::new(self.plugin, || watch(&listener))?;
        let view = if native { viewer.run(|v| Ok(v.view()))? } else { std::ptr::null_mut() };
        Ok(Viewer { _listener: listener, viewer, view })
    }
}

/// Shows one stream. Can be dropped on any thread: that silences it, and then waits for the
/// plugin to drop its part. Fields are dropped in this order.
pub struct Viewer {
    _listener: events::Listener<Shown>,
    viewer: Owned<dyn stream::Viewer>,
    view: *mut c_void,
}

// SAFETY: everything else is `Send`, and the view is only handed out, for the
// main thread.
unsafe impl Send for Viewer {}

impl Viewer {
    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        &self.viewer.plugin().folder
    }

    /// What the system's windows are made of, for GPUI's `NativeView`. Without it
    /// the viewer sends pictures.
    pub fn view(&self) -> Option<NonNull<c_void>> {
        NonNull::new(self.view)
    }

    /// Takes one access unit. After an error, resume with a keyframe.
    pub fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String> {
        self.viewer.run(|v| v.decode(data, time))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::mpsc;

    use sleep_plugin::export::Exports;

    use super::*;

    /// Shows the bytes of a packet as pixels. Refuses data that starts with 255.
    struct TestViewer(bool, Pictures);
    impl stream::Viewer for TestViewer {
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

    #[test]
    fn a_viewer_draws_itself_or_sends_pictures() {
        let exports = Exports::new(|client| {
            client.stream().watch(|native, pictures| Ok(Box::new(TestViewer(native, pictures))));
            Ok(Box::new(()))
        });
        let plugin = Plugin::new(Path::new("watching"), exports).unwrap();
        let watcher = Watcher::of(plugin).unwrap();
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
}
