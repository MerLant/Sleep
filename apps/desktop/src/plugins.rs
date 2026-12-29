//! Plugins are folders in `sleep/plugins` next to the settings. Loading one
//! runs its code with all of our rights, so only folders the user has agreed
//! to are touched.
//!
//! A plugin can also take the client down with it. While one loads or runs, a
//! marker file names it; a marker found at startup means that the client did
//! not exit properly, and the plugin is switched off.
//!
//! A package is unpacked into `.incoming` and moved into place when the plugin
//! is not in memory: at once if it is new, at the next start if an older version
//! has been loaded. Files of a loaded library must not be replaced.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, anyhow};
use sleep_media_audio::{Extension, Track};
use sleep_media_capture::PLUGIN_FILE;
use sleep_plugin_package::{Manifest, Package};
use tracing::warn;

use crate::settings::Settings;

#[derive(Clone, Copy)]
pub enum Marker {
    Loading,
    Running,
}

impl Marker {
    fn path(self) -> Result<PathBuf> {
        let name = match self {
            Self::Loading => "loading",
            Self::Running => "running",
        };
        Ok(Settings::path()?.with_extension(name))
    }

    /// Notes which plugins are at work; none removes the file.
    pub fn set(self, plugins: &[String]) {
        if let Err(e) = self.path().and_then(|p| write(&p, plugins)) {
            warn!("plugin marker: {e:#}");
        }
    }
}

fn write(path: &Path, plugins: &[String]) -> Result<()> {
    if !plugins.is_empty() {
        fs::create_dir_all(path.parent().context("no parent folder")?)?;
        fs::write(path, plugins.join("\n"))?;
    } else if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn read(path: &Path) -> Vec<String> {
    fs::read_to_string(path).unwrap_or_default().lines().map(str::to_owned).collect()
}

/// What plugins can be needed for. Which ones do it on this system is not for
/// the client to know.
pub const CAPTURE: &str = "захват экрана";
pub const CODEC: &str = "видеокодек";

/// Tells what to do when no plugin does these things.
pub fn install_hint(needs: &[&str]) -> String {
    format!(
        "Нужен плагин: {}. Перетащите его файл в это окно. Какой подходит вашей системе, написано в README",
        needs.join(", ")
    )
}

pub fn directory() -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory")?.join("sleep").join("plugins"))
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
        .filter(|p| p.join(PLUGIN_FILE).is_file())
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

/// Folders of the plugins that this process has tried to load. Their libraries
/// may be in memory until exit, switched off or not.
static LOADED: Mutex<Vec<String>> = Mutex::new(vec![]);

fn is_loaded(name: &str) -> bool {
    LOADED.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|n| n == name)
}

pub fn load(name: &str) -> Result<()> {
    let folder = directory()?.join(name);
    if !is_loaded(name) {
        LOADED.lock().unwrap_or_else(PoisonError::into_inner).push(name.to_owned());
    }
    Marker::Loading.set(&[name.to_owned()]);
    let loaded = sleep_media_audio::load_plugin(&folder)
        .and_then(|found| Ok(found | sleep_media_capture::load_plugin(&folder)?))
        .and_then(|found| Ok(found | sleep_media_video::load_plugin(&folder)?));
    Marker::Loading.set(&[]);
    match loaded {
        Ok(true) => Ok(()),
        Ok(false) => Err(anyhow!("это не плагин Sleep")),
        Err(e) => Err(anyhow!(e)),
    }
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
    let loaded = is_loaded(&package.manifest.id);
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
    if loaded {
        return Ok(Outcome::AfterRestart);
    }
    move_into_place(plugins, &id)?;
    Ok(Outcome::Ready)
}

const INCOMING: &str = ".incoming";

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

/// Finishes the installations that waited for a restart.
fn finish_installing(plugins: &Path) -> Vec<String> {
    let mut notices = vec![];
    for entry in fs::read_dir(plugins.join(INCOMING)).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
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
    let mut crashed = false;
    for marker in [Marker::Loading, Marker::Running] {
        for name in marker.path().map(|p| read(&p)).unwrap_or_default() {
            if settings.plugins.contains(&name) {
                settings.plugins.retain(|p| *p != name);
                crashed = true;
                notices.push(format!("Sleep закрылся аварийно, пока работал плагин «{name}». Плагин выключен"));
            }
        }
        marker.set(&[]);
    }
    if crashed {
        settings.save();
    }
    for name in &settings.plugins {
        if let Err(e) = load(name) {
            notices.push(format!("Плагин «{name}» не загрузился: {e}"));
        }
    }
    settings.complete_extensions();
    notices
}

/// The plugins whose nodes these settings run, and those that work on `video`.
pub fn in_use(settings: &Settings, video: &[&str]) -> Vec<String> {
    let active = [Track::Microphone, Track::Voices].into_iter().flat_map(|t| settings.active_extensions(t));
    let mut names: Vec<_> =
        active.filter_map(|a| Extension::find(&a.id)?.plugin).chain(video.iter().copied()).map(str::to_owned).collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_lasts_until_it_is_cleared() {
        let path = std::env::temp_dir().join(format!("sleep-marker-{}", std::process::id()));
        write(&path, &["one".into(), "две".into()]).unwrap();
        assert_eq!(read(&path), ["one", "две"]);
        write(&path, &[]).unwrap();
        assert!(!path.exists() && read(&path).is_empty());
        write(&path, &[]).unwrap();
    }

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
        fs::remove_dir_all(&root).unwrap();
    }
}
