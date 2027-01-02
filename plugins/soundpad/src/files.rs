//! The user's sounds. Copies are kept in a folder, so moving or deleting the
//! original does no harm.

use std::path::Path;

use sleep_plugin::i18n::Catalog;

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
pub fn add(dir: &Path, file: &Path, catalog: &Catalog) -> Result<(), String> {
    if !fits(file) {
        return Err(catalog.tf("node.soundpad.supported_files", &[("types", &clip::TYPES.join(", "))]));
    }
    clip::load(file, catalog)?;
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let part = |part: Option<&std::ffi::OsStr>| part.and_then(|s| s.to_str()).map(str::to_owned);
    let (Some(stem), Some(extension)) = (part(file.file_stem()), part(file.extension())) else {
        return Err(catalog.t("node.soundpad.bad_filename").into());
    };
    let mut target = dir.join(format!("{stem}.{extension}"));
    let mut n = 2;
    while target.exists() {
        target = dir.join(format!("{stem} {n}.{extension}"));
        n += 1;
    }
    std::fs::copy(file, target).map(drop).map_err(|e| e.to_string())
}
