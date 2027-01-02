//! The folder with the user's plugins. Nothing in here runs them.
//!
//! A package is unpacked into `.incoming` and moved into place when the plugin
//! is not in memory: at once if it is new, at the next start if an older version
//! has been loaded. Files of a loaded library must not be replaced, nor removed: a
//! plugin that is deleted while it is loaded leaves a note there, and goes at the next
//! start.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use sleep_i18n::{locale, t, tf};
use sleep_plugin::PLUGIN_FILE;
use sleep_plugin_package::{Manifest, Package};

const INCOMING: &str = ".incoming";
const REMOVED: &str = ".removed";

/// A folder that contains a plugin.
#[derive(Debug, PartialEq)]
pub struct Installed {
    pub folder: String,
    /// The folder's name and nothing else if it was put there by hand.
    pub title: String,
    pub about: String,
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Ready to be loaded.
    Ready,
    /// Takes the place of the old version at the next start.
    AfterRestart,
}

pub struct Store {
    folder: PathBuf,
}

impl Store {
    /// The folder may not exist yet.
    pub fn new(folder: PathBuf) -> Self {
        Self { folder }
    }

    /// Looks at names and manifests only.
    pub fn list(&self) -> Vec<Installed> {
        let mut found: Vec<_> = fs::read_dir(&self.folder)
            .into_iter()
            .flatten()
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| p.join(PLUGIN_FILE).is_file() && !p.file_name().is_some_and(|f| self.note(f).exists()))
            .filter_map(|p| {
                let folder = p.file_name()?.to_str()?.to_owned();
                let (title, about) = match Manifest::read(&p) {
                    Ok(m) => {
                        let lang = locale();
                        (format!("{} {}", m.name_for(&lang), m.version), m.about_for(&lang).to_owned())
                    }
                    Err(_) => (folder.clone(), String::new()),
                };
                Some(Installed { folder, title, about })
            })
            .collect();
        found.sort_by(|a, b| a.folder.cmp(&b.folder));
        found
    }

    /// The version of this plugin that is there now.
    pub fn version(&self, id: &str) -> Option<String> {
        let folder = self.folder.join(id);
        folder.join(PLUGIN_FILE).is_file().then(|| {
            // Put there by hand, without a manifest.
            Manifest::read(&folder).map_or_else(|_| t("plugins.no_version"), |m| m.version)
        })
    }

    /// `loaded` is whether the plugin is in memory.
    pub fn install(&self, package: &mut Package, loaded: bool) -> Result<Outcome> {
        let id = package.manifest.id.clone();
        let incoming = self.folder.join(INCOMING);
        // Complete once it has its final name.
        let part = incoming.join(format!("{id}.part"));
        remove(&part)?;
        package.unpack(&part)?;
        remove(&incoming.join(&id))?;
        fs::rename(&part, incoming.join(&id))?;
        if self.note(&id).exists() {
            fs::remove_file(self.note(&id))?;
        }
        if loaded {
            return Ok(Outcome::AfterRestart);
        }
        self.move_into_place(&id)?;
        Ok(Outcome::Ready)
    }

    /// Deletes a plugin that has been switched off. `loaded` is as for [`Self::install`].
    pub fn uninstall(&self, id: &str, loaded: bool) -> Result<()> {
        // An update that waits for a restart.
        remove(&self.folder.join(INCOMING).join(id))?;
        if !loaded {
            return remove(&self.folder.join(id));
        }
        fs::create_dir_all(self.folder.join(INCOMING))?;
        Ok(fs::write(self.note(id), "")?)
    }

    /// Finishes what waited for a restart, before any plugin is loaded. Returns what the
    /// user should know.
    pub fn finish(&self) -> Vec<String> {
        let mut notices = vec![];
        for entry in fs::read_dir(self.folder.join(INCOMING)).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(id) = name.strip_suffix(REMOVED) {
                if let Err(e) = remove(&self.folder.join(id)).and_then(|()| Ok(fs::remove_file(entry.path())?)) {
                    notices.push(tf("plugins.remove_failed", &[("name", &id), ("error", &format!("{e:#}"))]));
                }
                continue;
            }
            // Ids have no dots: this is an unfinished `.part`, or not ours.
            if name.contains('.') {
                continue;
            }
            if let Err(e) = self.move_into_place(&name) {
                notices.push(tf("plugins.update_failed", &[("name", &name), ("error", &format!("{e:#}"))]));
            }
        }
        notices
    }

    /// Exists while the plugin waits to be deleted.
    fn note(&self, id: impl AsRef<OsStr>) -> PathBuf {
        let mut name = id.as_ref().to_owned();
        name.push(REMOVED);
        self.folder.join(INCOMING).join(name)
    }

    fn move_into_place(&self, id: &str) -> Result<()> {
        remove(&self.folder.join(id))?;
        Ok(fs::rename(self.folder.join(INCOMING).join(id), self.folder.join(id))?)
    }
}

fn remove(folder: &Path) -> Result<()> {
    if folder.exists() {
        fs::remove_dir_all(folder)?;
    }
    Ok(())
}
