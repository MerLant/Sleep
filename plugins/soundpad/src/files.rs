//! The user's sounds. Copies are kept in a folder, so moving or deleting the
//! original does no harm.

use std::path::Path;

use crate::clip;

fn fits(path: &Path) -> bool {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
    clip::TYPES.iter().any(|known| extension.eq_ignore_ascii_case(known))
}

/// File names, sorted. Files dropped into the folder by hand count too.
pub fn list(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
    let mut names: Vec<_> = entries
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| fits(p) && p.is_file())
        .filter_map(|p| Some(p.file_name()?.to_str()?.to_owned()))
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names
}

/// Copies a file into the folder if it can be played.
pub fn add(dir: &Path, file: &Path) -> Result<(), String> {
    if !fits(file) {
        return Err(format!("подходят файлы {}", clip::TYPES.join(", ")));
    }
    clip::load(file)?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let part = |part: Option<&std::ffi::OsStr>| part.and_then(|s| s.to_str()).map(str::to_owned);
    let (Some(stem), Some(extension)) = (part(file.file_stem()), part(file.extension())) else {
        return Err("непонятное имя файла".into());
    };
    let mut target = dir.join(format!("{stem}.{extension}"));
    let mut n = 2;
    while target.exists() {
        target = dir.join(format!("{stem} {n}.{extension}"));
        n += 1;
    }
    std::fs::copy(file, target).map(drop).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_checked_copied_and_listed() {
        let root = std::env::temp_dir().join(format!("sleep-files-{}", std::process::id()));
        let dir = root.join("files");
        std::fs::create_dir_all(&root).unwrap();
        let (good, bad, other) = (root.join("Гонг.WAV"), root.join("bad.mp3"), root.join("notes.txt"));
        std::fs::write(&good, clip::tests::wav(48_000, 1, 0.1)).unwrap();
        std::fs::write(&bad, b"content").unwrap();
        std::fs::write(&other, b"content").unwrap();

        assert!(list(&dir).is_empty());
        add(&dir, &good).unwrap();
        add(&dir, &good).unwrap();
        assert!(add(&dir, &bad).is_err() && add(&dir, &other).is_err());
        assert_eq!(list(&dir), ["Гонг 2.WAV", "Гонг.WAV"]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
