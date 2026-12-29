//! Plugins in this process. The one place that opens their libraries; what they
//! export is run by the crates for sound and video.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, RwLock};

use crate::host::{PLUGIN_FILE, check_version};
use crate::raw;
use crate::video::{self, RawVideo};

/// The interfaces a library has, one or several.
#[derive(Clone, Copy, Default)]
pub struct Exports {
    pub nodes: Option<&'static raw::Library>,
    pub video: Option<&'static RawVideo>,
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

/// Gets the folders of all plugins whose code may be running.
pub type Observer = fn(&[String]);

struct Uses {
    /// A folder is here once for every use.
    folders: Vec<String>,
    observer: Option<Observer>,
}

static USES: Mutex<Uses> = Mutex::new(Uses { folders: vec![], observer: None });

impl Uses {
    fn report(&self) {
        if let Some(observer) = self.observer {
            let mut folders = self.folders.clone();
            folders.sort();
            folders.dedup();
            observer(&folders);
        }
    }
}

/// Calls `observer` whenever a plugin starts or stops being used, one call at a
/// time and before any code of the plugin runs. It must not use plugins itself.
/// Once this returns, the previous observer is not called any more.
pub fn observe(observer: Option<Observer>) {
    USES.lock().unwrap_or_else(PoisonError::into_inner).observer = observer;
}

/// Held by everything that calls a plugin, for as long as the plugin may have
/// something running: from before the first call until after the last.
pub struct InUse(String);

impl InUse {
    pub fn new(folder: &str) -> Self {
        let mut uses = USES.lock().unwrap_or_else(PoisonError::into_inner);
        let first = !uses.folders.iter().any(|f| f == folder);
        uses.folders.push(folder.to_owned());
        if first {
            uses.report();
        }
        Self(folder.to_owned())
    }
}

impl Drop for InUse {
    fn drop(&mut self) {
        let mut uses = USES.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = uses.folders.iter().position(|f| *f == self.0) {
            uses.folders.swap_remove(i);
        }
        if !uses.folders.contains(&self.0) {
            uses.report();
        }
    }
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
    unsafe { Ok(Exports { nodes: get(library, raw::ENTRY)?, video: get(library, video::ENTRY)? }) }
}

impl Plugin {
    /// Checks what can be checked without calling the plugin. Leaks, as plugins
    /// are never unloaded.
    pub fn new(directory: &Path, exports: Exports) -> Result<&'static Self, String> {
        let Exports { nodes, video } = exports;
        let versions = [nodes.map(|e| e.abi_version), video.map(|e| e.abi_version)];
        if versions.iter().all(Option::is_none) {
            return Err("это не плагин Sleep".into());
        }
        versions.into_iter().flatten().try_for_each(check_version)?;
        if !video.is_none_or(RawVideo::is_complete) {
            return Err("в плагине нет обязательных функций".into());
        }
        Ok(Box::leak(Box::new(Self { folder: folder_of(directory)?, directory: directory.to_owned(), exports })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::{Describe, Video, export};

    struct Watcher;
    impl Describe for Watcher {
        const VIDEO: Video = Video { sharing: None, watch: Some(|_, _| Err("не сейчас".into())) };
    }

    #[test]
    fn useless_libraries_are_refused() {
        let new = |exports| Plugin::new(Path::new("/plugins/one"), exports).map(|p| p.folder.as_str());
        assert!(new(Exports::default()).unwrap_err().contains("не плагин"));
        let video = |raw: RawVideo| new(Exports { video: Some(Box::leak(Box::new(raw))), ..Exports::default() });
        let old = RawVideo { abi_version: raw::ABI_VERSION + 1, ..export::<Watcher>() };
        assert!(video(old).unwrap_err().contains("версии"));
        assert_eq!(video(export::<Watcher>()), Ok("one"));
        for useless in [
            RawVideo { watch: None, decode: None, close: None, ..export::<Watcher>() },
            RawVideo { decode: None, ..export::<Watcher>() },
        ] {
            assert!(video(useless).unwrap_err().contains("обязательных"));
        }
        let nodes = Box::leak(Box::new(raw::Library {
            abi_version: raw::ABI_VERSION,
            plugin_count: 0,
            plugins: std::ptr::null(),
        }));
        assert_eq!(new(Exports { nodes: Some(nodes), ..Exports::default() }), Ok("one"));
    }

    #[test]
    fn a_plugin_is_in_use_until_its_last_user_is_gone() {
        static SEEN: Mutex<Vec<Vec<String>>> = Mutex::new(vec![]);
        observe(Some(|folders| SEEN.lock().unwrap().push(folders.to_vec())));
        let (b, a) = (InUse::new("b"), InUse::new("a"));
        let again = InUse::new("a");
        drop(a);
        drop(again);
        observe(None);
        drop(b);
        assert_eq!(*SEEN.lock().unwrap(), [vec!["b"], vec!["a", "b"], vec!["b"]]);
    }

    #[test]
    fn a_file_that_does_not_open_can_be_replaced() {
        assert!(load(Path::new("/nowhere/missing")).is_err());
        assert!(!is_in_memory("missing") && loaded(&["missing".into()]).is_empty());
    }
}
