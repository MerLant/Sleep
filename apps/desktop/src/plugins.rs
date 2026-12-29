//! Plugins are folders in `sleep/plugins` next to the settings. Loading one
//! runs its code with all of our rights, so only folders the user has agreed
//! to are touched.
//!
//! A plugin can also take the client down with it. While one loads or runs, a
//! marker file names it; a marker found at startup means that the client did
//! not exit properly, and the plugin is switched off.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use sleep_media_audio::{Extension, Track};
use sleep_media_capture::PLUGIN_FILE;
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
        std::fs::create_dir_all(path.parent().context("no parent folder")?)?;
        std::fs::write(path, plugins.join("\n"))?;
    } else if path.exists() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn read(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path).unwrap_or_default().lines().map(str::to_owned).collect()
}

/// What plugins can be needed for. Which ones do it on this system is not for
/// the client to know.
pub const CAPTURE: &str = "захват экрана";
pub const CODEC: &str = "видеокодек";

/// Tells what to do when no plugin does these things.
pub fn install_hint(needs: &[&str]) -> String {
    format!(
        "Установите и включите в настройках: {}. Какой плагин подходит вашей системе, написано в README",
        needs.join(", ")
    )
}

pub fn directory() -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory")?.join("sleep").join("plugins"))
}

/// Folders that contain a plugin. Looks at names only, loads nothing.
pub fn list() -> Vec<String> {
    let entries = directory().and_then(|d| Ok(std::fs::read_dir(d)?));
    let mut names: Vec<_> = entries
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.join(PLUGIN_FILE).is_file())
        .filter_map(|p| Some(p.file_name()?.to_str()?.to_owned()))
        .collect();
    names.sort();
    names
}

pub fn load(name: &str) -> Result<()> {
    let folder = directory()?.join(name);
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

/// Loads what the user has agreed to. Returns what they should know.
pub fn start(settings: &mut Settings) -> Vec<String> {
    let mut notices = vec![];
    for marker in [Marker::Loading, Marker::Running] {
        for name in marker.path().map(|p| read(&p)).unwrap_or_default() {
            if settings.plugins.contains(&name) {
                settings.plugins.retain(|p| *p != name);
                notices.push(format!("Sleep закрылся аварийно, пока работал плагин «{name}». Плагин выключен"));
            }
        }
        marker.set(&[]);
    }
    if !notices.is_empty() {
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
}
