//! `include/sleep_plugin.h` in Rust, and the adapter from [`Plugin`] to it.

use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use crate::{Block, Control, Event, Node, Place, Plugin, Track};

pub const ABI_VERSION: u32 = 1;
pub const ENTRY: &str = "sleep_plugin_library";
pub type Entry = unsafe extern "C" fn() -> *const Library;

pub const SWITCH: u32 = 0;
pub const RANGE: u32 = 1;
pub const ANYWHERE: u32 = 0;
pub const BEFORE_GATE: u32 = 1;
pub const AFTER_GATE: u32 = 2;
pub const OFF: u32 = 0;
pub const MICROPHONE: u32 = 1;
pub const VOICES: u32 = 2;
pub const FILE: u32 = 0;
pub const STOP: u32 = 1;

#[repr(C)]
pub struct RawParam {
    pub id: *const c_char,
    pub name: *const c_char,
    pub unit: *const c_char,
    pub control: u32,
    pub min: f32,
    pub max: f32,
    pub step: f32,
    pub initial: f32,
}

#[repr(C)]
pub struct RawEvent {
    pub kind: u32,
    pub path: *const c_char,
}

#[repr(C)]
pub struct RawPlugin {
    pub id: *const c_char,
    pub name: *const c_char,
    pub about: *const c_char,
    pub place: u32,
    pub max_channels: u32,
    pub param_count: u32,
    pub params: *const RawParam,
    pub on_by_default: u32,
    /// Separated by spaces; null without files.
    pub file_types: *const c_char,
    pub user_data: *mut c_void,
    pub check_file: Option<unsafe extern "C" fn(*const RawPlugin, *const c_char, *mut c_char, u32) -> i32>,
    pub create: Option<unsafe extern "C" fn(*const RawPlugin, *const c_char, *mut c_char, u32) -> *mut c_void>,
    pub configure: Option<unsafe extern "C" fn(*mut c_void, *const f32, u32)>,
    pub event: Option<unsafe extern "C" fn(*mut c_void, *const RawEvent)>,
    pub process: Option<unsafe extern "C" fn(*mut c_void, *mut Block, *mut c_char, u32) -> i32>,
    pub destroy: Option<unsafe extern "C" fn(*mut c_void)>,
}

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

type Handle = Box<dyn Node>;

/// Writes a message, cut at a character boundary, into the caller's buffer.
///
/// # Safety
/// `error` must be null or have room for `size` bytes.
pub(crate) unsafe fn report(message: &str, error: *mut c_char, size: u32) {
    if error.is_null() || size == 0 {
        return;
    }
    let mut end = message.len().min(size as usize - 1);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    // SAFETY: `end` + 1 bytes fit, as the caller guarantees.
    unsafe {
        std::ptr::copy_nonoverlapping(message.as_ptr(), error.cast(), end);
        *error.add(end) = 0;
    }
}

// A panic must not cross the C boundary: it would abort the client.
pub(crate) const PANIC: &str = "паника в плагине";

unsafe extern "C" fn create(
    plugin: *const RawPlugin,
    directory: *const c_char,
    error: *mut c_char,
    size: u32,
) -> *mut c_void {
    // SAFETY: the client passes back a description made by `export`, whose
    // `user_data` is a `&'static Plugin`, and a valid path.
    let (plugin, directory) =
        unsafe { (&*(*plugin).user_data.cast::<Plugin>(), CStr::from_ptr(directory).to_string_lossy()) };
    match catch_unwind(|| (plugin.create)(Path::new(&*directory))).unwrap_or_else(|_| Err(PANIC.into())) {
        Ok(node) => Box::into_raw(Box::<Handle>::new(node)).cast(),
        Err(e) => {
            // SAFETY: the client's buffer.
            unsafe { report(&e, error, size) };
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn check_file(plugin: *const RawPlugin, path: *const c_char, error: *mut c_char, size: u32) -> i32 {
    // SAFETY: as for `create`.
    let (plugin, path) = unsafe { (&*(*plugin).user_data.cast::<Plugin>(), CStr::from_ptr(path).to_string_lossy()) };
    let Some(files) = &plugin.files else { return 0 };
    match catch_unwind(|| (files.check)(Path::new(&*path))).unwrap_or_else(|_| Err(PANIC.into())) {
        Ok(()) => 0,
        Err(e) => {
            // SAFETY: the client's buffer.
            unsafe { report(&e, error, size) };
            1
        }
    }
}

unsafe extern "C" fn configure(node: *mut c_void, values: *const f32, count: u32) {
    // SAFETY: `node` comes from `create`; `values` holds `count` numbers.
    let (node, values) = unsafe {
        let values = if count == 0 { &[] } else { std::slice::from_raw_parts(values, count as usize) };
        (&mut *node.cast::<Handle>(), values)
    };
    let _ = catch_unwind(AssertUnwindSafe(|| node.configure(values)));
}

unsafe extern "C" fn event(node: *mut c_void, event: *const RawEvent) {
    // SAFETY: `node` comes from `create`; the event is valid during the call.
    let (node, event) = unsafe {
        let event = &*event;
        let event = match event.kind {
            FILE if !event.path.is_null() => {
                Event::File(CStr::from_ptr(event.path).to_string_lossy().into_owned().into())
            }
            STOP => Event::Stop,
            _ => return,
        };
        (&mut *node.cast::<Handle>(), event)
    };
    let _ = catch_unwind(AssertUnwindSafe(|| node.event(event)));
}

unsafe extern "C" fn process(node: *mut c_void, block: *mut Block, error: *mut c_char, size: u32) -> i32 {
    // SAFETY: `node` comes from `create`, and `block` is the client's.
    let (node, block) = unsafe { (&mut *node.cast::<Handle>(), &mut *block) };
    match catch_unwind(AssertUnwindSafe(|| node.process(block))).unwrap_or_else(|_| Err(PANIC.into())) {
        Ok(()) => 0,
        Err(e) => {
            // SAFETY: the client's buffer.
            unsafe { report(&e, error, size) };
            1
        }
    }
}

unsafe extern "C" fn destroy(node: *mut c_void) {
    // SAFETY: `node` comes from `create` and is not used again.
    let node = unsafe { Box::from_raw(node.cast::<Handle>()) };
    let _ = catch_unwind(AssertUnwindSafe(|| drop(node)));
}
