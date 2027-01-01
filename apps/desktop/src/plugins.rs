//! The user's plugins are in `sleep/plugins` next to the settings. Loading one
//! runs its code with all of our rights, so only folders the user has agreed
//! to are touched.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use sleep_client::settings::Settings;
use sleep_plugin::export::Exports;
use sleep_plugin_host::loader;
use sleep_plugin_package::Package;

use crate::store::{Installed, Outcome, Store};

pub fn directory() -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory")?.join("sleep").join("plugins"))
}

/// Where a plugin keeps files of its own. Reinstalling it leaves them alone.
pub fn files(folder: &str) -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory")?.join("sleep").join("files").join(folder))
}

fn store() -> Result<Store> {
    directory().map(Store::new)
}

/// Loads nothing.
pub fn list() -> Vec<Installed> {
    store().map(|s| s.list()).unwrap_or_default()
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
    let installed = store()?.version(&package.manifest.id);
    Ok(Offer { package, installed })
}

pub fn install(package: &mut Package) -> Result<Outcome> {
    let loaded = loader::is_in_memory(&package.manifest.id);
    store()?.install(package, loaded)
}

/// Deletes a plugin that has been switched off. Its [files] stay.
pub fn uninstall(id: &str) -> Result<()> {
    store()?.uninstall(id, loader::is_in_memory(id))
}

fn load(name: &str) -> Result<()> {
    let folder = directory()?.join(name);
    loader::load(&folder).map(drop).map_err(|e| anyhow!(e))
}

/// Come with the client: the microphone and the speakers, and what goes through the room.
const OURS: [(&str, Exports); 2] =
    [("devices", sleep_plugin_devices::PLUGIN), ("channel", sleep_plugin_channel::PLUGIN)];

/// Loads what the user has agreed to. Returns what they should know.
pub fn start(settings: &mut Settings) -> Vec<String> {
    for (name, plugin) in OURS {
        loader::add(name, plugin);
        settings.plugins.retain(|p| p != name);
        settings.plugins.insert(0, name.into());
    }
    let mut notices = store().map(|s| s.finish()).unwrap_or_default();
    for name in &settings.plugins {
        if let Err(e) = load(name) {
            notices.push(format!("Плагин «{name}» не загрузился: {e}"));
        }
    }
    notices
}
