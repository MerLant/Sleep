use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use sleep_plugin::PLUGIN_FILE;
use sleep_plugin_package::*;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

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

/// How many there are in all its folders.
fn files(folder: &Path) -> usize {
    let entries = fs::read_dir(folder).unwrap().map(|e| e.unwrap().path());
    entries.map(|path| if path.is_dir() { files(&path) } else { 1 }).sum()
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
    assert_eq!(files(&out), 4);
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
    assert_eq!(format!("{error:#}"), "this is not a Sleep plugin");
    t.put("plugin.toml", &TOML.replace("demo", "../demo"));
    assert!(Manifest::read(&t.0).is_err());
}

#[test]
fn an_archive_cannot_write_outside_its_folder() {
    let t = Temp::new("escape");
    let file = t.0.join("bad.sleepplugin");
    let mut archive = ZipWriter::new(File::create(&file).unwrap());
    for (name, text) in [(MANIFEST, TOML), (&*format!("{}/{PLUGIN_FILE}", platform()), ""), ("common/../../x", "x")] {
        archive.start_file(name, SimpleFileOptions::default()).unwrap();
        archive.write_all(text.as_bytes()).unwrap();
    }
    archive.finish().unwrap();
    assert!(Package::open(&file).unwrap().unpack(&t.0.join("a/out")).is_err());
    assert!(!t.0.join("x").exists() && !t.0.join("a/x").exists());
}
