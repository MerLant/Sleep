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

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sleep_plugin::host::PLUGIN_FILE;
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// Name of the plugin's folder; never changes. Lower-case Latin letters,
    /// digits, `_` and `-`.
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub about: String,
}

impl Manifest {
    fn parse(text: &str) -> Result<Self> {
        let manifest: Self = toml::from_str(text).with_context(|| format!("ошибка в {MANIFEST}"))?;
        let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
        if manifest.id.is_empty() || !manifest.id.bytes().all(plain) {
            bail!("у плагина неверный id «{}»", manifest.id);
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
        let mut archive = ZipArchive::new(File::open(path)?).map_err(|_| anyhow!("это не плагин Sleep"))?;
        let mut text = String::new();
        archive
            .by_name(MANIFEST)
            .map_err(|_| anyhow!("это не плагин Sleep: внутри нет {MANIFEST}"))?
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
            bail!("нет сборки для вашей системы ({platform}), есть только для {}", self.platforms.join(", "));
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
        let path = entry.enclosed_name().context("в архиве недопустимый путь")?;
        let Some(path) = place(&path) else { continue };
        if entry.is_dir() {
            continue;
        }
        if entry.is_symlink() {
            bail!("в архиве ссылка вместо файла: {}", path.display());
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
        bail!("в {} нет ни одной сборки, например {}/{PLUGIN_FILE}", folder.display(), platform());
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
    Ok(parts.with_context(|| format!("непонятное имя файла: {}", path.display()))?.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("sleep-package-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn put(&self, name: &str, text: &str) {
            let path = self.0.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const TOML: &str = "id = \"demo\"\nname = \"Демо\"\nversion = \"1.2\"\n";

    #[test]
    fn only_what_this_system_needs_is_unpacked() {
        let t = Temp::new("unpack");
        let here = platform();
        t.put("in/plugin.toml", TOML);
        t.put("in/common/model/a.bin", "model");
        t.put(&format!("in/{here}/{PLUGIN_FILE}"), "library");
        t.put(&format!("in/{here}/lib/b.bin"), "extra");
        t.put("in/plan9-mips/plugin.so", "other");
        t.put("in/.DS_Store", "junk");
        let file = t.0.join("demo.sleepplugin");
        pack(&t.0.join("in"), &file).unwrap();

        let mut package = Package::open(&file).unwrap();
        assert_eq!((package.manifest.name.as_str(), package.manifest.about.as_str()), ("Демо", ""));
        assert_eq!(package.platforms.len(), 2);
        let out = t.0.join("out");
        package.unpack(&out).unwrap();
        assert_eq!(Manifest::read(&out).unwrap(), package.manifest);
        let mut files = vec![];
        walk(&out, &mut files).unwrap();
        assert_eq!(files.len(), 4);
        assert_eq!(fs::read_to_string(out.join(PLUGIN_FILE)).unwrap(), "library");
        assert_eq!(fs::read_to_string(out.join("model/a.bin")).unwrap(), "model");
        assert_eq!(fs::read_to_string(out.join("lib/b.bin")).unwrap(), "extra");
    }

    #[test]
    fn what_is_no_plugin_for_this_system_is_refused() {
        let t = Temp::new("refuse");
        let file = t.0.join("demo.sleepplugin");
        t.put("in/plugin.toml", TOML);
        assert!(pack(&t.0.join("in"), &file).is_err());
        t.put("in/plan9-mips/plugin.so", "other");
        pack(&t.0.join("in"), &file).unwrap();
        let mut package = Package::open(&file).unwrap();
        let error = package.unpack(&t.0.join("out")).unwrap_err().to_string();
        assert!(error.contains("plan9-mips") && !t.0.join("out").exists());

        t.put("song.mp3", "not a zip");
        let error = Package::open(&t.0.join("song.mp3")).err().unwrap();
        assert_eq!(format!("{error:#}"), "это не плагин Sleep");
        assert!(Manifest::parse(&TOML.replace("demo", "../demo")).is_err());
    }

    #[test]
    fn an_archive_cannot_write_outside_its_folder() {
        let t = Temp::new("escape");
        let file = t.0.join("bad.sleepplugin");
        let mut archive = ZipWriter::new(File::create(&file).unwrap());
        for (name, text) in [(MANIFEST, TOML), (&*format!("{}/{PLUGIN_FILE}", platform()), ""), ("common/../../x", "x")]
        {
            archive.start_file(name, SimpleFileOptions::default()).unwrap();
            archive.write_all(text.as_bytes()).unwrap();
        }
        archive.finish().unwrap();
        assert!(Package::open(&file).unwrap().unpack(&t.0.join("a/out")).is_err());
        assert!(!t.0.join("x").exists() && !t.0.join("a/x").exists());
    }
}
