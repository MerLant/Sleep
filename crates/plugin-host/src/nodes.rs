//! Runs the nodes of plugins. Trust ends here: what a plugin does is checked,
//! though nothing can stop native code that wants to do harm.

use std::mem::ManuallyDrop;

use sleep_plugin::sound::{Block, Event, Kind, Node, Source};

use crate::loader::{Owned, Plugin};

/// Makes a node of a kind that this plugin has offered. May be slow.
pub fn create(plugin: &'static Plugin, kind: &Kind, source: Source) -> Result<Box<dyn Node>, String> {
    let node = Owned::new(plugin, || (kind.create)(&plugin.directory, source))?;
    Ok(Box::new(External(ManuallyDrop::new(node))))
}

/// A node that lives in a plugin. What it leaves in the outputs after an error means
/// nothing.
struct External(ManuallyDrop<Owned<dyn Node>>);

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
    use sleep_plugin::sound::{CHUNK, MONO};

    use super::*;

    fn plugin(directory: &str) -> &'static Plugin {
        Plugin::new(Path::new(directory), Exports::new(|_| Ok(Box::new(())))).unwrap()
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

    static BAD: &Kind = &Kind {
        id: "bad",
        name: "",
        about: "",
        inputs: MONO,
        outputs: MONO,
        params: &[],
        create: |directory, _| {
            if directory == Path::new("/refuse") { Err("не хочу".into()) } else { Ok(Box::new(Bad(0.0))) }
        },
    };

    #[test]
    fn failures_are_contained() {
        assert_eq!(create(plugin("/refuse"), BAD, Source::Microphone).err().unwrap(), "не хочу");
        for (how, expected) in [(0.0, "неверный звук"), (1.0, "ошибка"), (2.0, "паника")] {
            let mut node = create(plugin("/bad"), BAD, Source::Microphone).unwrap();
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
    static SLOW: &Kind = &Kind {
        id: "slow",
        name: "",
        about: "",
        inputs: MONO,
        outputs: MONO,
        params: &[],
        create: |_, _| Ok(Box::new(Slow(DESTROYED.lock().unwrap().clone().unwrap()))),
    };

    #[test]
    fn a_node_is_destroyed_on_another_thread() {
        let (tx, destroyed) = mpsc::channel();
        *DESTROYED.lock().unwrap() = Some(tx);
        drop(create(plugin("/slow"), SLOW, Source::Microphone).unwrap());
        let thread = destroyed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(thread, std::thread::current().id());
        assert!(destroyed.try_recv().is_err());
    }
}
