//! The sound that goes with a screen: the client's side of
//! [`sleep_plugin::sound`].

use std::any::Any;

use sleep_plugin::loader::{InUse, Plugin};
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
    pub fn of(plugin: &'static Plugin) -> Option<Self> {
        Some(Self { plugin, sound: plugin.exports.sound? })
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
    use sleep_plugin::video::Video;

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
        let video = Video { sharing: None, watch: Some(|_, _| Err("не сейчас".into())) };
        let exports = Exports { video: Some(video), sound: Some(SOUND), ..Exports::NONE };
        let listener = Listener::of(Plugin::new(Path::new("hearing"), exports).unwrap()).unwrap();
        assert_eq!(listener.apps().unwrap()[0].name, "Плеер");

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
