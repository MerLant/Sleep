//! The C interface of audio plugins, and the adapter from [`Plugin`] to it.
//!
//! `include/sleep_plugin.h` is generated from the types and comments here, in
//! [`codec`](crate::codec) and in [`screen`](crate::screen): see
//! `tests/header.rs`.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;

use crate::export::{Gate, Running, code, guard};
use crate::{Block, Control, Event, Node, Place, Plugin, Track};

/// The `abi_version` of everything a plugin exports.
pub const ABI_VERSION: u32 = 1;
pub const ENTRY: &str = "sleep_plugin_library";
pub type Entry = unsafe extern "C" fn() -> *const Library;

/// The value of a parameter is 0 or 1.
pub const SWITCH: u32 = 0;
pub const RANGE: u32 = 1;
/// Where a node usually belongs. The user may still move it.
pub const ANYWHERE: u32 = 0;
pub const BEFORE_GATE: u32 = 1;
/// For nodes that bring sounds of their own. They are offered for the microphone
/// only, not for received voices.
pub const AFTER_GATE: u32 = 2;
pub const OFF: u32 = 0;
pub const MICROPHONE: u32 = 1;
/// The received voices: each of them has its own node.
pub const VOICES: u32 = 2;
/// The user clicked one of the files kept for this node. Read it on another
/// thread.
pub const FILE: u32 = 0;
/// Fall silent; also sent when the user mutes.
pub const STOP: u32 = 1;

#[repr(C)]
pub struct RawParam {
    /// Identifies the value in settings; never change it.
    pub id: *const c_char,
    pub name: *const c_char,
    pub unit: *const c_char,
    /// A switch or a range; `min`, `max` and `step` are those of a range.
    pub control: u32,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub initial: f32,
}

#[repr(C)]
pub struct RawEvent {
    /// File or stop.
    pub kind: u32,
    /// Of the file; valid during the call only.
    pub path: *const c_char,
}

#[repr(C)]
pub struct RawPlugin {
    /// Unique among all plugins; never change it. Only a-z, 0-9, _ and -.
    pub id: *const c_char,
    pub name: *const c_char,
    pub about: *const c_char,
    /// Anywhere, before or after the gate.
    pub place: u32,
    /// 1 or 2. The node is left out of tracks with more channels.
    pub max_channels: u32,
    pub param_count: u32,
    pub params: *const RawParam,
    /// Off, microphone or voices: runs there once the user allows the plugin.
    pub on_by_default: u32,
    /// File name extensions separated by spaces, such as "wav mp3", or null. If
    /// given, the user can add files; the client keeps copies of them and shows
    /// a button for each.
    pub file_types: *const c_char,
    /// Not touched by the client.
    pub user_data: *mut c_void,
    /// Optional. Returns 0 if the file is of use, or anything else with a reason
    /// in `error`. Runs on any thread and may be slow.
    pub check_file: Option<
        unsafe extern "C" fn(plugin: *const RawPlugin, path: *const c_char, error: *mut c_char, error_size: u32) -> i32,
    >,
    /// Creates a node, or returns null with a message in `error`. Runs on a
    /// thread of its own and may be slow. `directory` is the plugin's folder.
    pub create: Option<
        unsafe extern "C" fn(
            plugin: *const RawPlugin,
            directory: *const c_char,
            error: *mut c_char,
            error_size: u32,
        ) -> *mut c_void,
    >,
    /// All parameter values in declared order. First called before `process`.
    pub configure: Option<unsafe extern "C" fn(node: *mut c_void, values: *const f32, count: u32)>,
    /// Runs on the audio thread, too.
    pub event: Option<unsafe extern "C" fn(node: *mut c_void, event: *const RawEvent)>,
    /// Returns 0, or anything else with a message in `error`: the node is then
    /// switched off. Runs on the audio thread and must take far less than 10 ms.
    pub process:
        Option<unsafe extern "C" fn(node: *mut c_void, block: *mut Block, error: *mut c_char, error_size: u32) -> i32>,
    pub destroy: Option<unsafe extern "C" fn(node: *mut c_void)>,
}

/// What `sleep_plugin_library()` returns.
#[repr(C)]
pub struct Library {
    pub abi_version: u32,
    pub plugin_count: u32,
    pub plugins: *const RawPlugin,
}

// SAFETY: descriptions are never written after they are built.
unsafe impl Sync for Library {}
unsafe impl Send for Library {}

fn text(s: &str) -> *const c_char {
    CString::new(s.replace('\0', "")).unwrap_or_default().into_raw()
}

/// Describes `plugins` in C terms. Leaks, as a library is never unloaded.
pub fn export(plugins: &'static [Plugin]) -> &'static Library {
    let list: Vec<RawPlugin> = plugins
        .iter()
        .map(|p| {
            let params: Vec<RawParam> = p
                .params
                .iter()
                .map(|param| {
                    let (control, (min, max, step, unit)) = match param.control {
                        Control::Switch => (SWITCH, (0.0, 1.0, 1.0, "")),
                        Control::Range { min, max, step, unit } => (RANGE, (min, max, step, unit)),
                    };
                    RawParam {
                        id: text(param.id),
                        name: text(param.name),
                        unit: text(unit),
                        control,
                        min,
                        max,
                        step,
                        initial: param.initial,
                    }
                })
                .collect();
            RawPlugin {
                id: text(p.id),
                name: text(p.name),
                about: text(p.about),
                place: match p.place {
                    Place::Anywhere => ANYWHERE,
                    Place::BeforeGate => BEFORE_GATE,
                    Place::AfterGate => AFTER_GATE,
                },
                max_channels: p.max_channels,
                param_count: params.len() as u32,
                params: params.leak().as_ptr(),
                on_by_default: match p.on_by_default {
                    None => OFF,
                    Some(Track::Microphone) => MICROPHONE,
                    Some(Track::Voices) => VOICES,
                },
                file_types: p.files.as_ref().map_or(std::ptr::null(), |f| text(&f.types.join(" "))),
                user_data: std::ptr::from_ref(p).cast_mut().cast(),
                check_file: Some(check_file),
                create: Some(create),
                configure: Some(configure),
                event: Some(event),
                process: Some(process),
                destroy: Some(destroy),
            }
        })
        .collect();
    Box::leak(Box::new(Library {
        abi_version: ABI_VERSION,
        plugin_count: list.len() as u32,
        plugins: list.leak().as_ptr(),
    }))
}

type RunningNode = Running<dyn Node>;

unsafe extern "C" fn create(
    plugin: *const RawPlugin,
    directory: *const c_char,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    // SAFETY: the client passes back a description made by `export`, whose
    // `user_data` is a `&'static Plugin`, a valid path and its buffer.
    unsafe {
        let plugin = &*(*plugin).user_data.cast::<Plugin>();
        let directory = CStr::from_ptr(directory).to_string_lossy();
        RunningNode::open(Gate::new(()), error, size, || (plugin.create)(Path::new(&*directory)))
    }
}

unsafe extern "C" fn check_file(plugin: *const RawPlugin, path: *const c_char, error: *mut c_char, size: u32) -> i32 {
    // SAFETY: as for `create`.
    unsafe {
        let plugin = &*(*plugin).user_data.cast::<Plugin>();
        let path = CStr::from_ptr(path).to_string_lossy();
        let Some(files) = &plugin.files else { return 0 };
        code(guard(error, size, || (files.check)(Path::new(&*path))))
    }
}

unsafe extern "C" fn configure(node: *mut c_void, values: *const f32, count: u32) {
    // SAFETY: `node` comes from `create`; `values` holds `count` numbers.
    unsafe {
        let values = if count == 0 { &[] } else { std::slice::from_raw_parts(values, count as usize) };
        RunningNode::tell(node, |n| n.configure(values));
    }
}

unsafe extern "C" fn event(node: *mut c_void, event: *const RawEvent) {
    // SAFETY: `node` comes from `create`; the event is valid during the call.
    unsafe {
        let event = &*event;
        let event = match event.kind {
            FILE if !event.path.is_null() => {
                Event::File(CStr::from_ptr(event.path).to_string_lossy().into_owned().into())
            }
            STOP => Event::Stop,
            _ => return,
        };
        RunningNode::tell(node, |n| n.event(event));
    }
}

unsafe extern "C" fn process(node: *mut c_void, block: *mut Block, error: *mut c_char, size: u32) -> i32 {
    // SAFETY: `node` comes from `create`; the block and the buffer are the client's.
    unsafe {
        let block = &mut *block;
        RunningNode::call(node, error, size, |n| n.process(block))
    }
}

unsafe extern "C" fn destroy(node: *mut c_void) {
    // SAFETY: `node` comes from `create` and is not used again.
    unsafe { RunningNode::close(node) }
}
