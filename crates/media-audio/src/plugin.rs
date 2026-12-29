//! The client's side of `sleep_plugin.h`: describes the nodes of
//! plugins and runs them. Trust ends here: what a library returns is checked,
//! though nothing can stop native code that wants to do harm.

use std::ffi::c_void;
use std::path::Path;

use sleep_plugin::host::{self, c_path, slice, text};
use sleep_plugin::loader::InUse;
use sleep_plugin::raw::{self, RawEvent, RawPlugin};
use sleep_plugin::{Block, Control, Event, MAX_CHANNELS, Node, Param, Place, Track};

pub struct Described {
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    pub place: Place,
    pub max_channels: u32,
    pub on_by_default: Option<Track>,
    pub params: &'static [Param],
    pub file_types: &'static [&'static str],
    pub raw: &'static RawPlugin,
}

/// # Safety
/// `library` must be filled in as sleep_plugin.h requires, and live forever.
pub unsafe fn describe_all(library: &raw::Library) -> Result<Vec<Described>, String> {
    // SAFETY: guaranteed by the caller.
    unsafe { slice(library.plugins, library.plugin_count).iter().map(|p| describe(p)).collect() }
}

pub fn check_file(plugin: &'static RawPlugin, path: &Path) -> Result<(), String> {
    let Some(check) = plugin.check_file else { return Ok(()) };
    let path = c_path(path)?;
    // SAFETY: valid arguments; the interface allows any thread.
    host::call(|error, size| unsafe { check(plugin, path.as_ptr(), error, size) })
}

/// # Safety
/// `raw` must be filled in as sleep_plugin.h requires.
unsafe fn describe(raw: &'static RawPlugin) -> Result<Described, String> {
    if raw.create.is_none() || raw.process.is_none() || raw.destroy.is_none() {
        return Err("в плагине нет обязательных функций".into());
    }
    if !(1..=MAX_CHANNELS as u32).contains(&raw.max_channels) {
        return Err("плагин неверно указал число каналов".into());
    }
    let mut params = vec![];
    // SAFETY: guaranteed by the caller.
    unsafe {
        for p in slice(raw.params, raw.param_count) {
            let control = match p.control {
                raw::SWITCH => Control::Switch,
                raw::RANGE if p.min < p.max && p.step > 0.0 => {
                    Control::Range { min: p.min, max: p.max, step: p.step, unit: text(p.unit)? }
                }
                _ => return Err("плагин неверно описал параметр".into()),
            };
            params.push(Param { id: text(p.id)?, name: text(p.name)?, initial: p.initial, control });
        }
        let id = text(raw.id)?;
        // Becomes a folder name.
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
        if id.is_empty() || !id.bytes().all(plain) {
            return Err(format!("у плагина неверный id «{id}»"));
        }
        let file_types: Vec<_> = text(raw.file_types)?.split_whitespace().collect();
        let place = match raw.place {
            raw::BEFORE_GATE => Place::BeforeGate,
            raw::AFTER_GATE => Place::AfterGate,
            _ => Place::Anywhere,
        };
        let on_by_default = match raw.on_by_default {
            raw::MICROPHONE => Some(Track::Microphone),
            raw::VOICES => Some(Track::Voices),
            _ => None,
        };
        Ok(Described {
            id,
            name: text(raw.name)?,
            about: text(raw.about)?,
            place,
            max_channels: raw.max_channels,
            on_by_default,
            params: params.leak(),
            file_types: file_types.leak(),
            raw,
        })
    }
}

/// A node that lives in a plugin.
pub struct External {
    plugin: &'static RawPlugin,
    node: *mut c_void,
    /// `None` only while it is dropped.
    owned: Option<Owned>,
}

/// Destroys the node when it is dropped.
struct Owned {
    plugin: &'static RawPlugin,
    node: *mut c_void,
    /// Goes after `drop` has destroyed the node.
    _in_use: Option<InUse>,
}

// SAFETY: as for `External`.
unsafe impl Send for Owned {}

// SAFETY: the interface lets a node move between threads; `&mut self` rules
// out concurrent calls.
unsafe impl Send for External {}

impl External {
    pub fn create(plugin: &'static RawPlugin, directory: &Path, in_use: Option<InUse>) -> Result<Self, String> {
        let directory = c_path(directory)?;
        let create = plugin.create.ok_or("нет функции create")?;
        // SAFETY: valid arguments; `describe` accepted the plugin.
        let node = host::open(|error, size| unsafe { create(plugin, directory.as_ptr(), error, size) })?;
        Ok(Self { plugin, node, owned: Some(Owned { plugin, node, _in_use: in_use }) })
    }
}

impl Node for External {
    fn configure(&mut self, values: &[f32]) {
        if let Some(configure) = self.plugin.configure {
            // SAFETY: the node is alive, `values` outlives the call.
            unsafe { configure(self.node, values.as_ptr(), values.len() as u32) }
        }
    }

    fn event(&mut self, event: Event) {
        let Some(send) = self.plugin.event else { return };
        let path = match &event {
            Event::File(path) => match c_path(path) {
                Ok(path) => Some(path),
                Err(_) => return,
            },
            Event::Stop => None,
        };
        let raw = match &path {
            Some(path) => RawEvent { kind: raw::FILE, path: path.as_ptr() },
            None => RawEvent { kind: raw::STOP, path: std::ptr::null() },
        };
        // SAFETY: the node is alive, the event outlives the call.
        unsafe { send(self.node, &raw) }
    }

    fn process(&mut self, block: &mut Block) -> Result<(), String> {
        let process = self.plugin.process.ok_or("нет функции process")?;
        let before = block.clone();
        // SAFETY: the node is alive, the block and the buffer are ours.
        let done = host::call(|error, size| unsafe { process(self.node, block, error, size) }).and_then(|()| {
            let sound = block.channels().all(|(s, monitor)| s.iter().chain(monitor.iter()).all(|s| s.is_finite()));
            // Would poison every node that follows, and the encoder.
            if block.channels == before.channels && sound {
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
        if let Some(destroy) = self.plugin.destroy {
            // SAFETY: the node is alive and not used again.
            unsafe { destroy(self.node) }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, mpsc};
    use std::thread::ThreadId;
    use std::time::Duration;

    use sleep_plugin::host::PLUGIN_FILE;
    use sleep_plugin::{CHUNK, Plugin, loader};

    use super::*;
    use crate::extension::{Extension, Values, add_nodes};

    /// The example in C, compiled and loaded the way users' plugins are.
    #[test]
    fn a_plugin_in_c_runs() {
        let api = Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin");
        let dir = std::env::temp_dir().join(format!("sleep-plugin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = format!(
            "{}-{}",
            std::env::consts::ARCH,
            if cfg!(windows) {
                "pc-windows-msvc"
            } else if cfg!(target_os = "macos") {
                "apple-darwin"
            } else {
                "unknown-linux-gnu"
            }
        );
        let mut compiler = cc::Build::new();
        compiler.target(&target).host(&target).opt_level(2).cargo_metadata(false);
        let compiler = compiler.warnings(true).extra_warnings(true).warnings_into_errors(true).get_compiler();
        let mut build = compiler.to_command();
        build.current_dir(&dir).arg("-I").arg(api.join("include")).arg(api.join("examples/gain.c"));
        if compiler.is_like_msvc() {
            build.args(["/LD", "/utf-8"]).arg(format!("/Fe{PLUGIN_FILE}"));
        } else {
            build.args(["-shared", "-fPIC", "-o", PLUGIN_FILE, "-lm"]);
        }
        assert!(build.status().unwrap().success());

        let load = |dir: &Path| loader::load(dir).and_then(add_nodes);
        load(&dir).unwrap();
        load(&dir).unwrap();
        assert!(loader::is_in_memory(dir.file_name().unwrap().to_str().unwrap()));
        let gain = Extension::find("example_gain").unwrap();
        assert_eq!(gain.name, "Усиление");
        assert_eq!(gain.params[0].control, Control::Range { min: -20.0, max: 20.0, step: 1.0, unit: "дБ" });
        let mut node = gain.create().unwrap();
        node.configure(&gain.values(&Values::from([("gain".into(), 6.0)])));
        assert_eq!(gain.max_channels, 2);
        for channels in [1, 2] {
            let mut block = Block::mono([0.1; CHUNK], 0.25);
            block.channels = channels;
            block.samples[1] = [0.2; CHUNK];
            block.monitor[1][CHUNK - 1] = 0.5;
            node.process(&mut block).unwrap();
            assert!(block.samples[0].iter().all(|s| (s - 0.19953).abs() < 1e-4));
            let second = if channels == 2 { 0.39905 } else { 0.2 };
            assert!(block.samples[1].iter().all(|s| (s - second).abs() < 1e-4));
            assert_eq!((block.monitor[1][CHUNK - 1], block.speech, block.flags), (0.5, 0.25, Block::ACTIVE));
        }

        // Its id is taken now.
        let copy = dir.with_extension("copy");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::copy(dir.join(PLUGIN_FILE), copy.join(PLUGIN_FILE)).unwrap();
        assert!(load(&copy).unwrap_err().contains("занят"));
        for folder in [&dir, &copy] {
            // Windows keeps the file of a loaded library.
            assert!(std::fs::remove_dir_all(folder).is_ok() || cfg!(windows));
        }
        assert!(load(&dir.with_extension("none")).is_err());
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
        let library = raw::export(BAD);
        // SAFETY: made by `export`, which leaks.
        let raw = unsafe { &slice(library.plugins, library.plugin_count)[0] };
        let described = unsafe { describe(raw) }.unwrap();
        assert_eq!((described.place, described.on_by_default), (Place::BeforeGate, Some(Track::Voices)));
        assert_eq!(External::create(raw, Path::new("/refuse"), None).err().unwrap(), "не хочу");
        for (how, expected) in [(0.0, "неверный звук"), (1.0, "ошибка"), (2.0, "паника")] {
            let mut node = External::create(raw, Path::new("/"), None).unwrap();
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
        let library = raw::export(SLOW);
        // SAFETY: made by `export`, which leaks.
        let raw = unsafe { &slice(library.plugins, library.plugin_count)[0] };
        drop(External::create(raw, Path::new("/"), None).unwrap());
        let thread = destroyed.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_ne!(thread, std::thread::current().id());
        assert!(destroyed.try_recv().is_err());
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
