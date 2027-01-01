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
