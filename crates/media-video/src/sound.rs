//! The sound that goes with a screen: the client's side of
//! [`sleep_plugin::sound`].

use std::any::Any;

use sleep_plugin::loader::{InUse, Plugin, loaded};
pub use sleep_plugin::sound::{App, Listen, SoundEvent};
use sleep_plugin::sound::{Sink, Sound};

use crate::Running;

/// A plugin that can capture the sound of programs.
#[derive(Clone, Copy)]
pub struct Listener {
    plugin: &'static Plugin,
    sound: Sound,
}

impl Listener {
    /// Of these plugins, given by folder in the order they were switched on, the
    /// last one that fits, as for [`Watcher`](crate::Watcher).
    pub fn find(folders: &[String]) -> Option<Self> {
        loaded(folders).into_iter().rev().find_map(Self::of)
    }

    pub fn of(plugin: &'static Plugin) -> Option<Self> {
        Some(Self { plugin, sound: plugin.exports.sound? })
    }

    /// Folder name of the plugin.
    pub fn plugin(self) -> &'static str {
        &self.plugin.folder
    }

    /// Programs that can be captured. Slow, and may ask for permission.
    pub fn apps(self) -> Result<Vec<App>, String> {
        let _in_use = InUse::new(&self.plugin.folder);
        self.plugin.run(self.sound.apps)
    }

    /// `on_event` runs on the plugin's threads.
    pub fn start(self, listen: Listen, on_event: impl FnMut(SoundEvent) + Send + 'static) -> Result<Listening, String> {
        Running::start(self.plugin, on_event, |l| (self.sound.start)(listen, Sink::new(l.events()))).map(Listening)
    }
}

/// Sound that is being captured. Dropping it stops the plugin and waits for it.
pub struct Listening(#[expect(dead_code, reason = "only to be dropped")] Running<dyn Any + Send, SoundEvent>);

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use sleep_plugin::export::Exports;
    use sleep_plugin::loader;

    use super::*;

    static STOPPED: AtomicBool = AtomicBool::new(false);

    struct Capture(Sink);
    impl Drop for Capture {
        fn drop(&mut self) {
            STOPPED.store(true, Ordering::Relaxed);
            // Too late: must not reach the client.
            self.0.samples(vec![9.0; 2]);
        }
    }

    const SOUND: Sound = Sound {
        apps: || Ok(vec![App { id: "1".into(), name: "Плеер".into() }]),
        start: |listen, sink| match listen {
            Listen::Everything => panic!("expected in this test"),
            Listen::Apps(apps) => {
                sink.samples(vec![apps.len() as f32; 2]);
                Ok(Box::new(Capture(sink)))
            }
        },
    };

    #[test]
    fn sound_lasts_until_it_is_stopped() {
        let exports = Exports { sound: Some(SOUND), ..Exports::NONE };
        loader::add(Plugin::new(Path::new("hearing"), exports).unwrap());
        assert!(Listener::find(&[]).is_none());
        let listener = Listener::find(&["hearing".into()]).unwrap();
        assert_eq!((listener.plugin(), listener.apps().unwrap()[0].name.as_str()), ("hearing", "Плеер"));

        let start = |listen| {
            let (tx, events) = mpsc::channel();
            (listener.start(listen, move |e| drop(tx.send(e))), events)
        };
        let (listening, events) = start(Listen::Apps(vec!["1".into(), "2".into()]));
        drop(listening.unwrap());
        assert!(STOPPED.load(Ordering::Relaxed));
        assert!(matches!(&events.iter().collect::<Vec<_>>()[..], [SoundEvent::Samples(s)] if *s == [2.0; 2]));
        assert!(start(Listen::Everything).0.err().unwrap().contains("паника"));
    }
}
