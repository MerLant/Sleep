//! Plugins in this process. The one place that opens their libraries; what they
//! export is run by the crates for sound and video.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError, RwLock};

use crate::PLUGIN_FILE;
use crate::export::{BUILD, Exports, Header, SYMBOL};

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
    // SAFETY: the symbol is what `export!` has defined.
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
/// If the library has a [`SYMBOL`], it must be a [`Header`].
unsafe fn exports(library: &'static libloading::Library) -> Result<Exports, String> {
    // SAFETY: guaranteed by the caller; a library that is never closed keeps it.
    unsafe {
        let header = library
            .get::<*const Header>(SYMBOL.as_bytes())
            .map_err(|_| "это не плагин Sleep, или он собран для старой версии")?;
        check(*header)
    }
}

/// # Safety
/// `header` must point to a [`Header`] that lives forever.
unsafe fn check(header: *const Header) -> Result<Exports, String> {
    // SAFETY: guaranteed by the caller. Everything beyond `build` is understood
    // only if that is the same.
    unsafe {
        if (&raw const (*header).build).read() != BUILD {
            return Err("плагин собран для другой версии Sleep, его нужно пересобрать".into());
        }
        Ok(*(*header).exports)
    }
}

impl Plugin {
    /// Leaks, as plugins are never unloaded.
    pub fn new(directory: &Path, exports: Exports) -> Result<&'static Self, String> {
        let video = exports.video.is_some_and(|v| v.sharing.is_some() || v.watch.is_some());
        // Sound alone is of no use: it goes with a screen.
        if exports.nodes.is_empty() && exports.ui.is_none() && !video {
            return Err("в плагине ничего нет".into());
        }
        Ok(Box::leak(Box::new(Self { folder: folder_of(directory)?, directory: directory.to_owned(), exports })))
    }

    /// Everything that may run the plugin's code goes through here, dropping its
    /// objects too: a panic becomes an error, while elsewhere it would abort the
    /// client. `f` itself must not panic.
    pub fn run<T>(&self, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        let (mut f, mut result) = (Some(f), None);
        let finished = (self.exports.guard)(&mut || result = f.take().map(|f| f()));
        result.filter(|_| finished).unwrap_or_else(|| Err("паника в плагине".into()))
    }

    /// For what cannot fail. A panic is ignored.
    pub fn tell(&self, f: impl FnOnce()) {
        let _ = self.run(|| {
            f();
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::Video;

    #[test]
    fn useless_libraries_are_refused() {
        const WATCHER: Exports = Exports {
            video: Some(Video { sharing: None, watch: Some(|_, _| Err("не сейчас".into())) }),
            ..Exports::NONE
        };
        // SAFETY: a header that outlives the call.
        let checked = |build| unsafe { check(&Header { build, exports: &WATCHER }) };
        assert!(checked(BUILD).is_ok());
        assert!(checked([b'0'; 16]).err().unwrap().contains("пересобрать"));

        let new = |exports| Plugin::new(Path::new("/plugins/one"), exports).map(|p| p.folder.as_str());
        assert_eq!(new(WATCHER), Ok("one"));
        assert!(new(Exports::NONE).unwrap_err().contains("ничего"));
        let nothing = Exports { video: Some(Video { sharing: None, watch: None }), ..Exports::NONE };
        assert!(new(nothing).unwrap_err().contains("ничего"));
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
