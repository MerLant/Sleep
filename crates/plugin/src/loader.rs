//! Plugins in this process. The one place that opens their libraries; what they
//! export is run by the crates for sound and video.

use std::mem::ManuallyDrop;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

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

/// Something a plugin has made. All of its code runs through [`Plugin::run`], also
/// when it is dropped.
pub struct Owned<T: ?Sized> {
    plugin: &'static Plugin,
    inner: ManuallyDrop<Box<T>>,
}

impl<T: ?Sized> Owned<T> {
    pub fn new(plugin: &'static Plugin, create: impl FnOnce() -> Result<Box<T>, String>) -> Result<Self, String> {
        Ok(Self { plugin, inner: ManuallyDrop::new(plugin.run(create)?) })
    }

    pub fn plugin(&self) -> &'static Plugin {
        self.plugin
    }

    pub fn run<R>(&mut self, f: impl FnOnce(&mut T) -> Result<R, String>) -> Result<R, String> {
        self.plugin.run(|| f(&mut self.inner))
    }

    /// For what cannot fail. A panic is ignored.
    pub fn tell(&mut self, f: impl FnOnce(&mut T)) {
        self.plugin.tell(|| f(&mut self.inner));
    }
}

impl<T: ?Sized> Drop for Owned<T> {
    fn drop(&mut self) {
        // SAFETY: nothing uses it after this.
        self.plugin.tell(|| unsafe { ManuallyDrop::drop(&mut self.inner) });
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
    fn a_file_that_does_not_open_can_be_replaced() {
        assert!(load(Path::new("/nowhere/missing")).is_err());
        assert!(!is_in_memory("missing") && loaded(&["missing".into()]).is_empty());
    }
}
