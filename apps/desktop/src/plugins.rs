//! Plugins are folders in `sleep/plugins` next to the settings. Loading one
//! runs its code with all of our rights, so only folders the user has agreed
//! to are touched.
//!
//! A package is unpacked into `.incoming` and moved into place when the plugin
//! is not in memory: at once if it is new, at the next start if an older version
//! has been loaded. Files of a loaded library must not be replaced, nor removed: a
//! plugin that is deleted while it is loaded leaves a note there, and goes at the next
//! start.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use sleep_plugin::PLUGIN_FILE;
use sleep_plugin::loader;
use sleep_plugin_package::{Manifest, Package};

use crate::settings::Settings;

/// What to do without a video plugin. Which one works on this system is not for the
/// client to know.
pub const INSTALL_VIDEO: &str = "Перетащите файл плагина в это окно. Какой подходит вашей системе, написано в README";

pub fn directory() -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory")?.join("sleep").join("plugins"))
}

/// Where a plugin keeps files of its own. Reinstalling it leaves them alone.
pub fn data(folder: &str) -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory")?.join("sleep").join("files").join(folder))
}

/// A folder that contains a plugin.
#[derive(Debug, PartialEq)]
pub struct Installed {
    pub folder: String,
    /// The folder's name and nothing else if it was put there by hand.
    pub title: String,
    pub about: String,
}

/// Looks at names and manifests only, loads nothing.
pub fn list() -> Vec<Installed> {
    directory().map(|d| list_in(&d)).unwrap_or_default()
}

fn list_in(plugins: &Path) -> Vec<Installed> {
    let mut found: Vec<_> = fs::read_dir(plugins)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.join(PLUGIN_FILE).is_file() && !p.file_name().is_some_and(|f| note(plugins, f).exists()))
        .filter_map(|p| {
            let folder = p.file_name()?.to_str()?.to_owned();
            let (title, about) = match Manifest::read(&p) {
                Ok(m) => (format!("{} {}", m.name, m.version), m.about),
                Err(_) => (folder.clone(), String::new()),
            };
            Some(Installed { folder, title, about })
        })
        .collect();
    found.sort_by(|a, b| a.folder.cmp(&b.folder));
    found
}

pub fn load(name: &str) -> Result<()> {
    let folder = directory()?.join(name);
    loader::load(&folder).and_then(sleep_media_audio::add_nodes).map_err(|e| anyhow!(e))
}

/// A package the user is asked about.
pub struct Offer {
    pub package: Package,
    /// The version that is there now.
    pub installed: Option<String>,
}

/// Reads a package without running or writing anything.
pub fn open(file: &Path) -> Result<Offer> {
    let package = Package::open(file)?;
    package.check_platform()?;
    let folder = directory()?.join(&package.manifest.id);
    let installed = folder.join(PLUGIN_FILE).is_file().then(|| {
        // Put there by hand, without a manifest.
        Manifest::read(&folder).map_or_else(|_| "без версии".into(), |m| m.version)
    });
    Ok(Offer { package, installed })
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Ready to be loaded.
    Ready,
    /// Takes the place of the old version at the next start.
    AfterRestart,
}

pub fn install(package: &mut Package) -> Result<Outcome> {
    let loaded = loader::is_in_memory(&package.manifest.id);
    install_in(&directory()?, package, loaded)
}

fn install_in(plugins: &Path, package: &mut Package, loaded: bool) -> Result<Outcome> {
    let id = package.manifest.id.clone();
    let incoming = plugins.join(INCOMING);
    // Complete once it has its final name.
    let part = incoming.join(format!("{id}.part"));
    remove(&part)?;
    package.unpack(&part)?;
    remove(&incoming.join(&id))?;
    fs::rename(&part, incoming.join(&id))?;
    if note(plugins, &id).exists() {
        fs::remove_file(note(plugins, &id))?;
    }
    if loaded {
        return Ok(Outcome::AfterRestart);
    }
    move_into_place(plugins, &id)?;
    Ok(Outcome::Ready)
}

const INCOMING: &str = ".incoming";
const REMOVED: &str = ".removed";

/// Exists while the plugin waits to be deleted.
fn note(plugins: &Path, id: impl AsRef<OsStr>) -> PathBuf {
    let mut name = id.as_ref().to_owned();
    name.push(REMOVED);
    plugins.join(INCOMING).join(name)
}

/// Deletes a plugin that has been switched off. Its [data] stays.
pub fn uninstall(id: &str) -> Result<()> {
    uninstall_in(&directory()?, id, loader::is_in_memory(id))
}

fn uninstall_in(plugins: &Path, id: &str, loaded: bool) -> Result<()> {
    // An update that waits for a restart.
    remove(&plugins.join(INCOMING).join(id))?;
    if !loaded {
        return remove(&plugins.join(id));
    }
    fs::create_dir_all(plugins.join(INCOMING))?;
    Ok(fs::write(note(plugins, id), "")?)
}

fn remove(folder: &Path) -> Result<()> {
    if folder.exists() {
        fs::remove_dir_all(folder)?;
    }
    Ok(())
}

fn move_into_place(plugins: &Path, id: &str) -> Result<()> {
    remove(&plugins.join(id))?;
    Ok(fs::rename(plugins.join(INCOMING).join(id), plugins.join(id))?)
}

/// Finishes what waited for a restart.
fn finish_installing(plugins: &Path) -> Vec<String> {
    let mut notices = vec![];
    for entry in fs::read_dir(plugins.join(INCOMING)).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(id) = name.strip_suffix(REMOVED) {
            if let Err(e) = remove(&plugins.join(id)).and_then(|()| Ok(fs::remove_file(entry.path())?)) {
                notices.push(format!("Плагин «{id}» не удалился: {e:#}"));
            }
            continue;
        }
        // Ids have no dots: this is an unfinished `.part`, or not ours.
        if name.contains('.') {
            continue;
        }
        if let Err(e) = move_into_place(plugins, &name) {
            notices.push(format!("Плагин «{name}» не обновился: {e:#}"));
        }
    }
    notices
}

/// Loads what the user has agreed to. Returns what they should know.
pub fn start(settings: &mut Settings) -> Vec<String> {
    let mut notices = directory().map(|d| finish_installing(&d)).unwrap_or_default();
    for name in &settings.plugins {
        if let Err(e) = load(name) {
            notices.push(format!("Плагин «{name}» не загрузился: {e}"));
        }
    }
    settings.complete_extensions();
    notices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loaded_plugin_is_replaced_at_the_next_start() {
        let root = std::env::temp_dir().join(format!("sleep-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let package = |version: &str| {
            let folder = root.join(version);
            let own = folder.join(sleep_plugin_package::platform());
            fs::create_dir_all(&own).unwrap();
            fs::write(own.join(PLUGIN_FILE), version).unwrap();
            fs::write(own.join(format!("only-in-{version}")), "").unwrap();
            let manifest =
                Manifest {
                    id: "demo".into(), name: "Демо".into(), version: version.into(), about: "О нём".into()
                };
            manifest.write(&folder).unwrap();
            let file = root.join(format!("{version}.sleepplugin"));
            sleep_plugin_package::pack(&folder, &file).unwrap();
            Package::open(&file).unwrap()
        };
        let plugins = root.join("plugins");
        let library = || fs::read_to_string(plugins.join("demo").join(PLUGIN_FILE)).unwrap();
        let titles = || list_in(&plugins).into_iter().map(|p| p.title).collect::<Vec<_>>();

        assert_eq!(install_in(&plugins, &mut package("1"), false).unwrap(), Outcome::Ready);
        assert_eq!((library().as_str(), titles()), ("1", vec!["Демо 1".to_owned()]));

        // Two updates in a row: the last one counts.
        assert_eq!(install_in(&plugins, &mut package("2"), true).unwrap(), Outcome::AfterRestart);
        assert_eq!(install_in(&plugins, &mut package("3"), true).unwrap(), Outcome::AfterRestart);
        assert_eq!((library().as_str(), titles()), ("1", vec!["Демо 1".to_owned()]));

        // Cut short while unpacking.
        fs::create_dir_all(plugins.join(INCOMING).join("other.part")).unwrap();
        assert!(finish_installing(&plugins).is_empty());
        assert_eq!((library().as_str(), titles()), ("3", vec!["Демо 3".to_owned()]));
        assert!(!plugins.join("demo/only-in-1").exists() && !plugins.join("other.part").exists());
        assert!(finish_installing(&plugins).is_empty());

        // Deleted while it is loaded: out of sight at once, gone after a restart.
        install_in(&plugins, &mut package("4"), true).unwrap();
        uninstall_in(&plugins, "demo", true).unwrap();
        assert!(titles().is_empty() && plugins.join("demo").exists());
        // Unless it is installed again before.
        install_in(&plugins, &mut package("5"), true).unwrap();
        assert!(finish_installing(&plugins).is_empty());
        assert_eq!(titles(), ["Демо 5"]);
        uninstall_in(&plugins, "demo", true).unwrap();
        assert!(finish_installing(&plugins).is_empty());
        assert!(!plugins.join("demo").exists() && !note(&plugins, "demo").exists());
        install_in(&plugins, &mut package("6"), false).unwrap();
        uninstall_in(&plugins, "demo", false).unwrap();
        assert!(!plugins.join("demo").exists());
        fs::remove_dir_all(&root).unwrap();
    }
}
