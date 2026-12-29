//! Runs the nodes of plugins. Trust ends here: what a plugin does is checked,
//! though nothing can stop native code that wants to do harm.

use std::path::Path;

use sleep_plugin::loader::{self, InUse};
use sleep_plugin::{Block, Control, Event, MAX_CHANNELS, Node, Plugin};

pub fn check(described: &Plugin) -> Result<(), String> {
    if !(1..=MAX_CHANNELS as u32).contains(&described.max_channels) {
        return Err("плагин неверно указал число каналов".into());
    }
    let usable = |control| match control {
        Control::Switch => true,
        Control::Range { min, max, step, .. } => min < max && step > 0.0,
    };
    if !described.params.iter().all(|p| usable(p.control)) {
        return Err("плагин неверно описал параметр".into());
    }
    // Becomes a folder name.
    let id = described.id;
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    if id.is_empty() || !id.bytes().all(plain) {
        return Err(format!("у плагина неверный id «{id}»"));
    }
    Ok(())
}

pub fn check_file(plugin: &loader::Plugin, described: &Plugin, path: &Path) -> Result<(), String> {
    let Some(files) = &described.files else { return Ok(()) };
    let _in_use = InUse::new(&plugin.folder);
    plugin.run(|| (files.check)(path))
}

/// A node that lives in a plugin.
pub struct External {
    plugin: &'static loader::Plugin,
    /// `None` only while it is dropped.
    owned: Option<Owned>,
}

/// Drops the node the way the plugin's code has to be run.
struct Owned {
    plugin: &'static loader::Plugin,
    /// `None` only while it is dropped.
    node: Option<Box<dyn Node>>,
    /// Goes after `drop` has dropped the node.
    _in_use: InUse,
}

impl External {
    pub fn create(plugin: &'static loader::Plugin, described: &Plugin) -> Result<Self, String> {
        let in_use = InUse::new(&plugin.folder);
        let node = plugin.run(|| (described.create)(&plugin.directory))?;
        Ok(Self { plugin, owned: Some(Owned { plugin, node: Some(node), _in_use: in_use }) })
    }

    fn node(&mut self) -> Option<&mut Box<dyn Node>> {
        self.owned.as_mut()?.node.as_mut()
    }
}

impl Node for External {
    fn configure(&mut self, values: &[f32]) {
        let plugin = self.plugin;
        if let Some(node) = self.node() {
            plugin.tell(|| node.configure(values));
        }
    }

    fn event(&mut self, event: Event) {
        let plugin = self.plugin;
        if let Some(node) = self.node() {
            plugin.tell(|| node.event(event));
        }
    }

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        let plugin = self.plugin;
        let node = self.node().ok_or("уже закрыто")?;
        let before = block.clone();
        let done = plugin.run(|| node.process(block)).and_then(|()| {
            // Would poison every node that follows, and the encoder.
            let mut sound = [&block.samples, &block.sounds, &block.monitor]
                .into_iter()
                .flat_map(|part| part.iter().take(before.channels as usize).flatten());
            if block.channels == before.channels && sound.all(|s| s.is_finite()) {
                Ok(())
            } else {
                Err("плагин выдал неверный звук".into())
            }
        });
        done.inspect_err(|_| *block = before)
    }
}

impl Drop for External {
    fn drop(&mut self) {
        // Often dropped by the audio thread, while a plugin may take its time to
        // free a model. If the thread does not start, it happens here.
        let owned = self.owned.take();
        let _ = std::thread::Builder::new().name("audio-plugin".into()).spawn(move || drop(owned));
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let node = self.node.take();
        self.plugin.tell(|| drop(node));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, mpsc};
    use std::thread::ThreadId;
    use std::time::Duration;

    use sleep_plugin::export::Exports;
    use sleep_plugin::{CHUNK, Param, Place, Track};

    use super::*;
    use crate::extension::{Extension, add_nodes};

    fn plugin(directory: &str, nodes: &'static [Plugin]) -> &'static loader::Plugin {
        loader::Plugin::new(Path::new(directory), Exports { nodes, ..Exports::NONE }).unwrap()
    }

    /// Fails in the way its parameter asks for.
    struct Bad(f32);
    impl Node for Bad {
        fn configure(&mut self, values: &[f32]) {
            self.0 = values[0];
        }
        fn process(&mut self, block: &mut Block) -> Result<(), String> {
            block.samples[0][3] = f32::NAN;
            match self.0 as u32 {
                0 => Ok(()),
                1 => Err("ошибка".repeat(200)),
                _ => panic!("expected in this test"),
            }
        }
    }

    static BAD: &[Plugin] = &[Plugin {
        id: "bad",
        name: "",
        about: "",
        place: Place::BeforeGate,
        max_channels: 1,
        on_by_default: Some(Track::Voices),
        files: None,
        params: &[Param {
            id: "how",
            name: "",
            initial: 0.0,
            control: Control::Range { min: 0.0, max: 2.0, step: 1.0, unit: "" },
        }],
        create: |directory| {
            if directory == Path::new("/refuse") { Err("не хочу".into()) } else { Ok(Box::new(Bad(0.0))) }
        },
    }];

    #[test]
    fn failures_are_contained_and_leave_the_signal() {
        assert_eq!(check(&BAD[0]), Ok(()));
        assert_eq!(External::create(plugin("/refuse", BAD), &BAD[0]).err().unwrap(), "не хочу");
        for (how, expected) in [(0.0, "неверный звук"), (1.0, "ошибка"), (2.0, "паника")] {
            let mut node = External::create(plugin("/bad", BAD), &BAD[0]).unwrap();
            node.configure(&[how]);
            let mut block = Block::mono([0.5; CHUNK], 0.0);
            assert!(node.process(&mut block).unwrap_err().contains(expected));
            assert_eq!(block.samples[0], [0.5; CHUNK]);
        }
    }

    /// Reports the thread that destroys it.
    struct Slow(mpsc::Sender<ThreadId>);
    impl Node for Slow {
        fn process(&mut self, _: &mut Block) -> Result<(), String> {
            Ok(())
        }
    }
    impl Drop for Slow {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }

    static DESTROYED: Mutex<Option<mpsc::Sender<ThreadId>>> = Mutex::new(None);
    static SLOW: &[Plugin] = &[Plugin {
        id: "slow",
        name: "",
        about: "",
        place: Place::Anywhere,
        max_channels: 1,
        on_by_default: None,
        files: None,
        params: &[],
        create: |_| Ok(Box::new(Slow(DESTROYED.lock().unwrap().clone().unwrap()))),
    }];

    #[test]
    fn a_node_is_destroyed_on_another_thread() {
        let (tx, destroyed) = mpsc::channel();
        *DESTROYED.lock().unwrap() = Some(tx);
        drop(External::create(plugin("/slow", SLOW), &SLOW[0]).unwrap());
        let thread = destroyed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(thread, std::thread::current().id());
        assert!(destroyed.try_recv().is_err());
    }

    #[test]
    fn an_id_is_taken_once() {
        static NODES: &[Plugin] = &[Plugin { id: "taken", files: None, ..SLOW[0] }];
        let first = plugin("/first", NODES);
        assert_eq!(add_nodes(first), Ok(()));
        assert_eq!(add_nodes(first), Ok(()));
        assert!(add_nodes(plugin("/second", NODES)).unwrap_err().contains("занят"));
        static WRONG: &[Plugin] = &[Plugin { id: "../up", files: None, ..SLOW[0] }];
        assert!(add_nodes(plugin("/wrong", WRONG)).unwrap_err().contains("неверный id"));
        assert!(Extension::find("../up").is_none());
    }

    #[test]
    fn a_plugin_can_ask_for_files() {
        crate::testing::install();
        let beeper = Extension::find(crate::testing::BEEPER).unwrap();
        assert_eq!(beeper.file_types, ["beep", "boop"]);
        assert_eq!(beeper.on_by_default, Some(Track::Microphone));
        assert_eq!(beeper.check_file(Path::new("/good")), Ok(()));
        assert_eq!(beeper.check_file(Path::new("/bad")), Err("плохой файл".into()));
    }
}
