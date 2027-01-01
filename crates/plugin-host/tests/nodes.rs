use std::path::Path;
use std::sync::{Mutex, mpsc};
use std::thread::ThreadId;
use std::time::Duration;

use sleep_plugin::export::Exports;
use sleep_plugin::sound::{CHUNK, MONO};

use sleep_plugin::sound::{Block, Kind, Node, Source};
use sleep_plugin_host::loader::Plugin;
use sleep_plugin_host::nodes::create;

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
    recorded: false,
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
        let mut block =
            Block { inputs: &[[0.5; CHUNK]], outputs: &mut output, speech: 0.0, volume: 1.0, packets: &mut vec![] };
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
    recorded: false,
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
