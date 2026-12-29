//! Plugins in this process. The one place that opens their libraries; what they
//! export is run by the crates for sound and video.

use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

use crate::codec::{self, RawCodec};
use crate::host::{PLUGIN_FILE, check_version};
use crate::raw;
use crate::screen::{self, RawScreen};

/// The interfaces a library has, one or several.
#[derive(Clone, Copy, Default)]
pub struct Exports {
    pub nodes: Option<&'static raw::Library>,
    pub screen: Option<&'static RawScreen>,
    pub codec: Option<&'static RawCodec>,
}

/// A plugin that is loaded, and stays so until the client exits.
pub struct Plugin {
    /// Name of its folder, by which the user allows it.
    pub folder: String,
    pub directory: PathBuf,
    pub exports: Exports,
}

/// A library that turned out to be of no use is in memory as well.
struct Loaded {
    folder: String,
    plugin: Result<&'static Plugin, String>,
}

static LOADED: RwLock<Vec<Loaded>> = RwLock::new(vec![]);

/// Loads the plugin in `directory` into this process, which runs its code with
/// all of our rights. Loading it again only returns it.
pub fn load(directory: &Path) -> Result<&'static Plugin, String> {
    let folder = folder_of(directory)?;
    // Held all the time, so that no library is loaded twice.
    let mut loaded = LOADED.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = loaded.iter().find(|l| l.folder == folder) {
        return known.plugin.clone();
    }
    // SAFETY: this runs foreign code; the user has agreed to that.
    let library = unsafe { libloading::Library::new(directory.join(PLUGIN_FILE)) }.map_err(|e| e.to_string())?;
    // Leaked: its code is used until the client exits.
    let library = Box::leak(Box::new(library));
    // SAFETY: the types are those of sleep_plugin.h, and what is returned stays
    // valid forever, as it requires.
    let plugin = unsafe { exports(library) }.and_then(|exports| Plugin::new(directory, exports));
    loaded.push(Loaded { folder, plugin: plugin.clone() });
    plugin
}

/// Adds a plugin that is linked in, for tests.
pub fn add(plugin: &'static Plugin) {
    let mut loaded = LOADED.write().unwrap_or_else(PoisonError::into_inner);
    loaded.push(Loaded { folder: plugin.folder.clone(), plugin: Ok(plugin) });
}

/// Those of these plugins that are loaded, in the given order.
pub fn loaded(folders: &[String]) -> Vec<&'static Plugin> {
    let loaded = LOADED.read().unwrap_or_else(PoisonError::into_inner);
    let find = |folder: &String| loaded.iter().find(|l| l.folder == *folder)?.plugin.clone().ok();
    folders.iter().filter_map(find).collect()
}

/// Whether the library in this folder must not be replaced any more.
pub fn is_in_memory(folder: &str) -> bool {
    LOADED.read().unwrap_or_else(PoisonError::into_inner).iter().any(|l| l.folder == folder)
}

fn folder_of(directory: &Path) -> Result<String, String> {
    Ok(directory.file_name().and_then(|n| n.to_str()).ok_or("непонятное имя папки")?.to_owned())
}

/// # Safety
/// The library must be as sleep_plugin.h requires.
unsafe fn exports(library: &'static libloading::Library) -> Result<Exports, String> {
    /// # Safety
    /// The function of this name must return a `T` that lives forever, or null.
    unsafe fn get<T>(library: &'static libloading::Library, name: &str) -> Result<Option<&'static T>, String> {
        // SAFETY: guaranteed by the caller.
        unsafe {
            let Ok(entry) = library.get::<unsafe extern "C" fn() -> *const T>(name.as_bytes()) else { return Ok(None) };
            entry().as_ref().map(Some).ok_or_else(|| "плагин ничего не описал".into())
        }
    }
    // SAFETY: guaranteed by the caller.
    unsafe {
        Ok(Exports {
            nodes: get(library, raw::ENTRY)?,
            screen: get(library, screen::ENTRY)?,
            codec: get(library, codec::ENTRY)?,
        })
    }
}

impl Plugin {
    /// Checks what can be checked without calling the plugin. Leaks, as plugins
    /// are never unloaded.
    pub fn new(directory: &Path, exports: Exports) -> Result<&'static Self, String> {
        let Exports { nodes, screen, codec } = exports;
        let versions = [nodes.map(|e| e.abi_version), screen.map(|e| e.abi_version), codec.map(|e| e.abi_version)];
        if versions.iter().all(Option::is_none) {
            return Err("это не плагин Sleep".into());
        }
        versions.into_iter().flatten().try_for_each(check_version)?;
        let complete = screen.is_none_or(|s| s.list.is_some() && s.start.is_some() && s.stop.is_some())
            && codec.is_none_or(is_complete);
        if !complete {
            return Err("в плагине нет обязательных функций".into());
        }
        Ok(Box::leak(Box::new(Self { folder: folder_of(directory)?, directory: directory.to_owned(), exports })))
    }
}

fn is_complete(raw: &RawCodec) -> bool {
    let encodes = raw.open_encoder.is_some();
    let encoder = raw.encode.is_some() && raw.set_bitrate.is_some() && raw.close_encoder.is_some();
    let formats = !raw.formats.is_null() && raw.format_count > 0;
    let decodes = raw.open_decoder.is_some();
    let decoder = raw.decode.is_some() && raw.close_decoder.is_some();
    let view = raw.open_view.is_none() || raw.close_view.is_some();
    (encodes || decodes) && (!encodes || encoder && formats) && (!decodes || decoder) && view
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn useless_libraries_are_refused() {
        let new = |exports| Plugin::new(Path::new("/plugins/one"), exports).map(|p| p.folder.as_str());
        let screen = |abi_version| -> &'static RawScreen {
            Box::leak(Box::new(RawScreen { abi_version, list: None, start: None, stop: None }))
        };
        assert!(new(Exports::default()).unwrap_err().contains("не плагин"));
        let old = Exports { screen: Some(screen(raw::ABI_VERSION + 1)), ..Exports::default() };
        assert!(new(old).unwrap_err().contains("версии"));
        let empty = Exports { screen: Some(screen(raw::ABI_VERSION)), ..Exports::default() };
        assert!(new(empty).unwrap_err().contains("обязательных"));
        let nodes = Box::leak(Box::new(raw::Library {
            abi_version: raw::ABI_VERSION,
            plugin_count: 0,
            plugins: std::ptr::null(),
        }));
        assert_eq!(new(Exports { nodes: Some(nodes), ..Exports::default() }), Ok("one"));
    }

    #[test]
    fn a_file_that_does_not_open_can_be_replaced() {
        assert!(load(Path::new("/nowhere/missing")).is_err());
        assert!(!is_in_memory("missing") && loaded(&["missing".into()]).is_empty());
    }
}
