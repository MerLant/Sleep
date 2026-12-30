//! Runs the nodes of plugins. Trust ends here: what a plugin does is checked,
//! though nothing can stop native code that wants to do harm.

use std::mem::ManuallyDrop;

use sleep_plugin::loader::{self, Owned};
use sleep_plugin::{Block, Control, Event, MAX_PORTS, Node, Plugin, Source};

use crate::graph::{ENDS, SOURCES};

pub fn check(described: &Plugin) -> Result<(), String> {
    if described.inputs.len().max(described.outputs.len()) > MAX_PORTS
        || (described.inputs.is_empty() && described.outputs.is_empty())
    {
        return Err("плагин неверно указал число входов и выходов".into());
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
    if id.is_empty() || !id.bytes().all(plain) || SOURCES.contains(&id) || ENDS.contains(&id) {
        return Err(format!("у плагина неверный id «{id}»"));
    }
    Ok(())
}

/// A node that lives in a plugin. What it leaves in the outputs after an error means
/// nothing.
pub struct External(ManuallyDrop<Owned<dyn Node>>);

impl External {
    pub fn create(plugin: &'static loader::Plugin, described: &Plugin, source: Source) -> Result<Self, String> {
        Ok(Self(ManuallyDrop::new(Owned::new(plugin, || (described.create)(&plugin.directory, source))?)))
    }
}

impl Node for External {
    fn configure(&mut self, values: &[f32]) {
        self.0.tell(|node| node.configure(values));
    }

    fn event(&mut self, event: Event) {
        self.0.tell(|node| node.event(event));
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self.0.run(|node| node.process(block))?;
        // Would poison every node that follows, and the encoder.
        if block.outputs.iter().flatten().all(|s| s.is_finite()) {
            Ok(())
        } else {
            Err("плагин выдал неверный звук".into())
        }
    }
}

impl Drop for External {
    fn drop(&mut self) {
        // SAFETY: nothing uses it after this.
        let node = unsafe { ManuallyDrop::take(&mut self.0) };
        // Often dropped by the audio thread, while a plugin may take its time to
        // free a model. If the thread does not start, it happens here.
        let _ = std::thread::Builder::new().name("audio-plugin".into()).spawn(move || drop(node));
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Mutex, mpsc};
    use std::thread::ThreadId;
    use std::time::Duration;

    use sleep_plugin::export::Exports;
    use sleep_plugin::{CHUNK, MONO, Param};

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
        fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
            block.outputs[0][3] = f32::NAN;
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
        inputs: MONO,
        outputs: MONO,
        params: &[Param {
            id: "how",
            name: "",
            initial: 0.0,
            control: Control::Range { min: 0.0, max: 2.0, step: 1.0, unit: "" },
        }],
        create: |directory, _| {
            if directory == Path::new("/refuse") { Err("не хочу".into()) } else { Ok(Box::new(Bad(0.0))) }
        },
    }];

    #[test]
    fn failures_are_contained() {
        assert_eq!(check(&BAD[0]), Ok(()));
        assert_eq!(External::create(plugin("/refuse", BAD), &BAD[0], Source::Microphone).err().unwrap(), "не хочу");
        for (how, expected) in [(0.0, "неверный звук"), (1.0, "ошибка"), (2.0, "паника")] {
            let mut node = External::create(plugin("/bad", BAD), &BAD[0], Source::Microphone).unwrap();
            node.configure(&[how]);
            let mut output = [[0.0; CHUNK]];
            let mut block = Block { inputs: &[[0.5; CHUNK]], outputs: &mut output, speech: 0.0 };
            assert!(node.process(&mut block).unwrap_err().contains(expected));
        }
    }

    /// Reports the thread that destroys it.
    struct Slow(mpsc::Sender<ThreadId>);
    impl Node for Slow {
        fn process(&mut self, _: &mut Block<'_>) -> Result<(), String> {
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
        inputs: MONO,
        outputs: MONO,
        params: &[],
        create: |_, _| Ok(Box::new(Slow(DESTROYED.lock().unwrap().clone().unwrap()))),
    }];

    #[test]
    fn a_node_is_destroyed_on_another_thread() {
        let (tx, destroyed) = mpsc::channel();
        *DESTROYED.lock().unwrap() = Some(tx);
        drop(External::create(plugin("/slow", SLOW), &SLOW[0], Source::Microphone).unwrap());
        let thread = destroyed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(thread, std::thread::current().id());
        assert!(destroyed.try_recv().is_err());
    }

    #[test]
    fn an_id_is_taken_once() {
        static NODES: &[Plugin] = &[Plugin { id: "taken", ..SLOW[0] }];
        let first = plugin("/first", NODES);
        assert_eq!(add_nodes(first), Ok(()));
        assert_eq!(add_nodes(first), Ok(()));
        assert!(add_nodes(plugin("/second", NODES)).unwrap_err().contains("занят"));
        static WRONG: &[Plugin] = &[Plugin { id: "../up", ..SLOW[0] }];
        assert!(add_nodes(plugin("/wrong", WRONG)).unwrap_err().contains("неверный id"));
        assert!(Extension::find("../up").is_none());
        for wrong in [Plugin { id: ENDS[0], ..SLOW[0] }, Plugin { inputs: &[], outputs: &[], ..SLOW[0] }] {
            assert!(check(&wrong).is_err());
        }
    }
}
