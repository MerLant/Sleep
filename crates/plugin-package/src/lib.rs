//! A plugin in one file, `NAME.sleepplugin`: a zip archive with builds for one
//! or several platforms.
//!
//! ```text
//! plugin.toml                 the manifest
//! common/…                    files for every platform, optional
//! macos-aarch64/plugin.dylib  a build and the files only it needs
//! linux-x86_64/plugin.so
//! ```
//!
//! Installed, a plugin is a folder: the manifest, and the contents of `common`
//! and of the platform's folder side by side.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sleep_i18n::{t, tf};
use sleep_plugin::PLUGIN_FILE;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

pub const EXTENSION: &str = "sleepplugin";
pub const MANIFEST: &str = "plugin.toml";
pub const COMMON: &str = "common";
const MANIFEST_LIMIT: u64 = 64 * 1024;

/// The platform this program is built for, as packages name it.
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Localized name and description of a plugin in `plugin.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestL10n {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// Name of the plugin's folder; never changes. Lower-case Latin letters,
    /// digits, `_` and `-`.
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub about: String,
    /// Optional translations keyed by language tag (e.g. `"ru"`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub l10n: BTreeMap<String, ManifestL10n>,
}

impl Manifest {
    /// Localized display name for `locale`, falling back to [`Self::name`].
    pub fn name_for(&self, locale: &str) -> &str {
        self.l10n.get(locale).and_then(|l| l.name.as_deref()).unwrap_or(&self.name)
    }

    /// Localized description for `locale`, falling back to [`Self::about`].
    pub fn about_for(&self, locale: &str) -> &str {
        self.l10n.get(locale).and_then(|l| l.about.as_deref()).unwrap_or(&self.about)
    }

    fn parse(text: &str) -> Result<Self> {
        let manifest: Self =
            toml::from_str(text).with_context(|| tf("package.manifest_error", &[("file", &MANIFEST)]))?;
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
        if manifest.id.is_empty() || !manifest.id.bytes().all(plain) {
            bail!("{}", tf("package.invalid_id", &[("id", &manifest.id)]));
        }
        Ok(manifest)
    }

    /// Of an installed plugin, or of a folder to be packed.
    pub fn read(folder: &Path) -> Result<Self> {
        let path = folder.join(MANIFEST);
        Self::parse(&fs::read_to_string(&path).with_context(|| path.display().to_string())?)
    }

    pub fn write(&self, folder: &Path) -> Result<()> {
        Ok(fs::write(folder.join(MANIFEST), toml::to_string(self)?)?)
    }
}

/// An open package. Nothing in it has run or been written anywhere.
pub struct Package {
    archive: ZipArchive<File>,
    pub manifest: Manifest,
    pub platforms: Vec<String>,
}

impl Package {
    pub fn open(path: &Path) -> Result<Self> {
        let mut archive = ZipArchive::new(File::open(path)?).map_err(|_| anyhow!(t("package.not_plugin")))?;
        let mut text = String::new();
        archive
            .by_name(MANIFEST)
            .map_err(|_| anyhow!(tf("package.missing_manifest", &[("file", &MANIFEST)])))?
            .take(MANIFEST_LIMIT)
            .read_to_string(&mut text)?;
        let manifest = Manifest::parse(&text)?;
        let mut platforms: Vec<_> =
            archive.file_names().filter_map(|name| Some(platform_of_library(&name.ok()?)?.to_owned())).collect();
        platforms.sort();
        Ok(Self { archive, manifest, platforms })
    }

    /// Fails if there is no build for this system.
    pub fn check_platform(&self) -> Result<()> {
        let platform = platform();
        if !self.platforms.contains(&platform) {
            let available = self.platforms.join(", ");
            bail!("{}", tf("package.no_platform", &[("platform", &platform), ("available", &available)]));
        }
        Ok(())
    }

    /// Writes what this system needs into `folder`, laid out as installed.
    pub fn unpack(&mut self, folder: &Path) -> Result<()> {
        self.check_platform()?;
        let platform = platform();
        extract(&mut self.archive, folder, |path| {
            if path == Path::new(MANIFEST) {
                return Some(path.to_owned());
            }
            let inside = path.strip_prefix(COMMON).or_else(|_| path.strip_prefix(&platform)).ok()?;
            Some(inside.to_owned())
        })
    }

    /// Writes everything into `folder`, laid out as in the package.
    pub fn unpack_all(&mut self, folder: &Path) -> Result<()> {
        extract(&mut self.archive, folder, |path| Some(path.to_owned()))
    }
}

/// `linux-x86_64` for `linux-x86_64/plugin.so`.
fn platform_of_library(name: &str) -> Option<&str> {
    let (platform, file) = name.split_once('/')?;
    let library = match platform.split_once('-')?.0 {
        "macos" => "plugin.dylib",
        "windows" => "plugin.dll",
        _ => "plugin.so",
    };
    (file == library).then_some(platform)
}

/// Writes the files of an archive to where `place` puts them in `folder`; it
/// leaves out a file by returning `None`.
pub fn extract(archive: &mut ZipArchive<File>, folder: &Path, place: impl Fn(&Path) -> Option<PathBuf>) -> Result<()> {
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        // `enclosed_name` keeps an archive from writing outside the folder.
        let path = entry.enclosed_name().context(t("package.bad_path"))?;
        let Some(path) = place(&path) else { continue };
        if entry.is_dir() {
            continue;
        }
        if entry.is_symlink() {
            bail!("{}", tf("package.symlink", &[("path", &path.display())]));
        }
        let target = folder.join(path);
        fs::create_dir_all(target.parent().context("no parent folder")?)?;
        std::io::copy(&mut entry, &mut File::create(&target)?).with_context(|| target.display().to_string())?;
    }
    Ok(())
}

/// Packs a folder that is laid out as a package. An existing file is replaced
/// only when the new one is complete.
pub fn pack(folder: &Path, file: &Path) -> Result<()> {
    Manifest::read(folder)?;
    let mut paths = vec![];
    walk(folder, &mut paths)?;
    paths.sort();
    let names: Vec<String> = paths.iter().map(|p| archive_name(p.strip_prefix(folder)?)).collect::<Result<_>>()?;
    if !names.iter().any(|n| platform_of_library(n).is_some()) {
        let plat = platform();
        bail!("{}", tf("package.no_build", &[("folder", &folder.display()), ("platform", &plat), ("file", &PLUGIN_FILE)]));
    }

    fs::create_dir_all(file.parent().context("no parent folder")?)?;
    let part = file.with_extension("part");
    let mut archive = ZipWriter::new(File::create(&part)?);
    for (path, name) in paths.iter().zip(names) {
        archive.start_file(name, SimpleFileOptions::default())?;
        std::io::copy(&mut File::open(path)?, &mut archive)?;
    }
    archive.finish()?.flush()?;
    Ok(fs::rename(part, file)?)
}

fn walk(folder: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        // .DS_Store and the like.
        if entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() { walk(&path, files)? } else { files.push(path) }
    }
    Ok(())
}

/// Archives use `/` on every system.
fn archive_name(path: &Path) -> Result<String> {
    let parts: Option<Vec<_>> = path
        .components()
        .map(|c| match c {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    Ok(parts.with_context(|| tf("package.bad_filename", &[("path", &path.display())]))?.join("/"))
}
