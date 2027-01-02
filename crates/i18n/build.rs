use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let locales_dir = manifest_dir.join("locales");
    println!("cargo:rerun-if-changed={}", locales_dir.display());

    let mut files: Vec<(String, PathBuf)> = fs::read_dir(&locales_dir)
        .expect("crates/i18n/locales directory must exist")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .filter_map(|p| {
            let code = p.file_stem()?.to_str()?.to_owned();
            println!("cargo:rerun-if-changed={}", p.display());
            Some((code, p))
        })
        .collect();
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = String::from("const BUILTIN: &[(&str, &str)] = &[\n");
    for (code, path) in files {
        let abs = path.canonicalize().unwrap_or(path);
        out.push_str(&format!("    ({code:?}, include_str!({:?})),\n", abs.to_string_lossy()));
    }
    out.push_str("];\n");

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    fs::write(out_dir.join("locales.rs"), out).unwrap();
}
