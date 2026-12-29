//! The client's side of `sleep_plugin.h`: opens libraries and runs the nodes
//! they create. Trust ends here: what a library returns is checked, though
//! nothing can stop native code that wants to do harm.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;

use libloading::{Library, Symbol};
use sleep_plugin::raw::{self, RawEvent, RawPlugin};
use sleep_plugin::{Block, Control, Event, MAX_CHANNELS, Node, Param, Place, Track};

/// File name of the library in a plugin's folder.
pub const PLUGIN_FILE: &str = if cfg!(target_os = "macos") {
    "plugin.dylib"
} else if cfg!(windows) {
    "plugin.dll"
} else {
    "plugin.so"
};
const ERROR_SIZE: usize = 512;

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

pub fn open(directory: &Path) -> Result<Vec<Described>, String> {
    // SAFETY: this runs foreign code; the user has agreed to that.
    let library = unsafe { Library::new(directory.join(PLUGIN_FILE)) }.map_err(|e| e.to_string())?;
    // Leaked: its code and texts are used until the client exits.
    let library: &'static Library = Box::leak(Box::new(library));
    // SAFETY: the types are those of sleep_plugin.h, and the returned
    // descriptions stay valid forever, as it requires.
    unsafe {
        let entry: Symbol<raw::Entry> =
            library.get(raw::ENTRY.as_bytes()).map_err(|_| "это не плагин Sleep".to_owned())?;
        let described = entry().as_ref().ok_or("плагин ничего не описал")?;
        if described.abi_version != raw::ABI_VERSION {
            return Err(format!(
                "плагин собран для версии {} интерфейса, а нужна {}",
                described.abi_version,
                raw::ABI_VERSION
            ));
        }
        describe_all(described)
    }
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
    let mut error = [0u8; ERROR_SIZE];
    // SAFETY: valid arguments; the interface allows any thread.
    let code = unsafe { check(plugin, path.as_ptr(), error.as_mut_ptr().cast(), ERROR_SIZE as u32) };
    if code == 0 { Ok(()) } else { Err(message(&error)) }
}

fn c_path(path: &Path) -> Result<CString, String> {
    path.to_str().and_then(|p| CString::new(p).ok()).ok_or_else(|| "непонятный путь".into())
}

/// # Safety
/// `data` must be null or point to `count` values that live forever.
unsafe fn slice<T>(data: *const T, count: u32) -> &'static [T] {
    if data.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(data, count as usize) } }
}

/// # Safety
/// `data` must be null or a C string that lives forever.
unsafe fn text(data: *const c_char) -> Result<&'static str, String> {
    if data.is_null() {
        return Ok("");
    }
    unsafe { CStr::from_ptr(data) }.to_str().map_err(|_| "описание плагина не в UTF-8".into())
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
}

// SAFETY: the interface lets a node move between threads; `&mut self` rules
// out concurrent calls.
unsafe impl Send for External {}

fn message(buffer: &[u8; ERROR_SIZE]) -> String {
    let text = CStr::from_bytes_until_nul(buffer).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
    if text.is_empty() { "ошибка без описания".into() } else { text }
}

impl External {
    pub fn create(plugin: &'static RawPlugin, directory: &Path) -> Result<Self, String> {
        let directory = c_path(directory)?;
        let create = plugin.create.ok_or("нет функции create")?;
        let mut error = [0u8; ERROR_SIZE];
        // SAFETY: valid arguments; `describe` accepted the plugin.
        let node = unsafe { create(plugin, directory.as_ptr(), error.as_mut_ptr().cast(), ERROR_SIZE as u32) };
        if node.is_null() { Err(message(&error)) } else { Ok(Self { plugin, node }) }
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
        let mut error = [0u8; ERROR_SIZE];
        // SAFETY: the node is alive, the block and the buffer are ours.
        let code = unsafe { process(self.node, block, error.as_mut_ptr().cast(), ERROR_SIZE as u32) };
        let failure = if code != 0 {
            message(&error)
        } else if block.channels != before.channels
            || !block.channels().all(|(samples, monitor)| samples.iter().chain(monitor.iter()).all(|s| s.is_finite()))
        {
            // Would poison every node that follows, and the encoder.
            "плагин выдал неверный звук".into()
        } else {
            return Ok(());
        };
        *block = before;
        Err(failure)
    }
}

impl Drop for External {
    fn drop(&mut self) {
        if let Some(destroy) = self.plugin.destroy {
            // SAFETY: the node is alive and not used again.
            unsafe { destroy(self.node) }
        }
    }
}

#[cfg(test)]
mod tests {
    use sleep_plugin::{CHUNK, Plugin};

    use super::*;
    use crate::extension::{Extension, Values, load_plugin};

    /// The example in C, compiled and loaded the way users' plugins are.
    #[test]
    fn a_plugin_in_c_runs() {
        let api = Path::new(env!("CARGO_MANIFEST_DIR")).join("../plugin");
        let dir = std::env::temp_dir().join(format!("sleep-plugin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let built = std::process::Command::new("cc")
            .args(["-shared", "-fPIC", "-O2", "-Wall", "-Wextra", "-Werror", "-I"])
            .arg(api.join("include"))
            .arg(api.join("examples/gain.c"))
            .arg("-o")
            .arg(dir.join(PLUGIN_FILE))
            .arg("-lm")
            .status()
            .unwrap();
        assert!(built.success());

        load_plugin(&dir).unwrap();
        load_plugin(&dir).unwrap();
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
        assert!(load_plugin(&copy).unwrap_err().contains("занят"));
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&copy).unwrap();
        assert!(load_plugin(&dir.with_extension("none")).is_err());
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
        assert_eq!(External::create(raw, Path::new("/refuse")).err().unwrap(), "не хочу");
        for (how, expected) in [(0.0, "неверный звук"), (1.0, "ошибка"), (2.0, "паника")] {
            let mut node = External::create(raw, Path::new("/")).unwrap();
            node.configure(&[how]);
            let mut block = Block::mono([0.5; CHUNK], 0.0);
            assert!(node.process(&mut block).unwrap_err().contains(expected));
            assert_eq!(block.samples[0], [0.5; CHUNK]);
        }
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
