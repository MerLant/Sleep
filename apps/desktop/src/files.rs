//! Files the user has added for an extension, such as the sounds of a
//! soundpad: a folder per extension next to the settings. Copies are kept
//! there, so moving or deleting the original does no harm, and reinstalling
//! the plugin does not either.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use sleep_media_audio::Extension;

pub fn directory(extension: &Extension) -> Result<PathBuf> {
    Ok(dirs::config_dir().context("no config directory")?.join("sleep").join("files").join(extension.id))
}

fn fits(types: &[&str], path: &Path) -> bool {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    types.iter().any(|known| extension.eq_ignore_ascii_case(known))
}

/// File names, sorted. Files dropped into the folder by hand count too.
pub fn list(dir: &Path, types: &[&str]) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
    let mut names: Vec<_> = entries
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| fits(types, p) && p.is_file())
        .filter_map(|p| Some(p.file_name()?.to_str()?.to_owned()))
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names
}

/// Copies a file into the folder once `check` has accepted it.
pub fn add(dir: &Path, types: &[&str], file: &Path, check: impl Fn(&Path) -> Result<(), String>) -> Result<()> {
    if !fits(types, file) {
        bail!("подходят файлы {}", types.join(", "));
    }
    check(file).map_err(|e| anyhow!(e))?;
    std::fs::create_dir_all(dir)?;
    let stem = file.file_stem().and_then(|s| s.to_str()).context("непонятное имя файла")?;
    let extension = file.extension().and_then(|s| s.to_str()).context("непонятное имя файла")?;
    let mut target = dir.join(format!("{stem}.{extension}"));
    let mut n = 2;
    while target.exists() {
        target = dir.join(format!("{stem} {n}.{extension}"));
        n += 1;
    }
    std::fs::copy(file, target)?;
    Ok(())
}

pub fn remove(dir: &Path, types: &[&str], name: &str) -> Result<()> {
    // Only what the list shows can be removed, never a path outside.
    if !list(dir, types).iter().any(|n| n == name) {
        bail!("такого файла нет");
    }
    Ok(std::fs::remove_file(dir.join(name))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_copied_listed_and_removed() {
        const TYPES: &[&str] = &["wav", "mp3"];
        let root = std::env::temp_dir().join(format!("sleep-files-{}", std::process::id()));
        let dir = root.join("files");
        std::fs::create_dir_all(&root).unwrap();
        let (good, bad, other) = (root.join("Гонг.WAV"), root.join("bad.mp3"), root.join("notes.txt"));
        for file in [&good, &bad, &other] {
            std::fs::write(file, b"content").unwrap();
        }
        let add = |file: &Path| {
            add(&dir, TYPES, file, |f| if f.ends_with("bad.mp3") { Err("плохой".into()) } else { Ok(()) })
        };

        assert!(list(&dir, TYPES).is_empty());
        add(&good).unwrap();
        add(&good).unwrap();
        assert!(add(&bad).is_err() && add(&other).is_err());
        assert_eq!(list(&dir, TYPES), ["Гонг 2.WAV", "Гонг.WAV"]);

        assert!(remove(&dir, TYPES, "../Гонг.WAV").is_err());
        assert!(good.exists());
        remove(&dir, TYPES, "Гонг.WAV").unwrap();
        assert_eq!(list(&dir, TYPES), ["Гонг 2.WAV"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
