use std::fs;
use std::path::PathBuf;

use sleep_desktop::store::{Outcome, Store};
use sleep_plugin::PLUGIN_FILE;
use sleep_plugin_package::{Manifest, Package, pack, platform};

/// A folder for plugins, and packages for it.
struct Disk {
    root: PathBuf,
    store: Store,
}

impl Disk {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("sleep-store-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { store: Store::new(root.join("plugins")), root }
    }

    /// Its library says which version it is.
    fn package(&self, version: &str) -> Package {
        let folder = self.root.join(version);
        let own = folder.join(platform());
        fs::create_dir_all(&own).unwrap();
        fs::write(own.join(PLUGIN_FILE), version).unwrap();
        fs::write(own.join(format!("only-in-{version}")), "").unwrap();
        let (id, name, about) = ("demo".into(), "Демо".into(), "О нём".into());
        Manifest { id, name, version: version.into(), about, l10n: Default::default() }.write(&folder).unwrap();
        let file = self.root.join(format!("{version}.sleepplugin"));
        pack(&folder, &file).unwrap();
        Package::open(&file).unwrap()
    }

    fn install(&self, version: &str, loaded: bool) -> Outcome {
        self.store.install(&mut self.package(version), loaded).unwrap()
    }

    /// What the client loads, if the plugin is there.
    fn library(&self) -> Option<String> {
        fs::read_to_string(self.root.join("plugins/demo").join(PLUGIN_FILE)).ok()
    }

    fn titles(&self) -> Vec<String> {
        self.store.list().into_iter().map(|p| p.title).collect()
    }

    fn restart(&self) {
        assert!(self.store.finish().is_empty());
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_new_plugin_is_ready_at_once() {
    let disk = Disk::new("new");
    assert!(disk.titles().is_empty(), "there is no folder yet");
    assert_eq!(disk.store.version("demo"), None);
    assert_eq!(disk.install("1", false), Outcome::Ready);
    let [found] = &disk.store.list()[..] else { panic!("one plugin") };
    assert_eq!((&*found.folder, &*found.title, &*found.about), ("demo", "Демо 1", "О нём"));
    assert_eq!(disk.store.version("demo").as_deref(), Some("1"));

    disk.store.uninstall("demo", false).unwrap();
    assert_eq!((disk.library(), disk.titles()), (None, vec![]));
}

#[test]
fn a_loaded_plugin_is_replaced_at_the_next_start() {
    let disk = Disk::new("update");
    disk.install("1", false);
    // Two updates in a row: the last one counts.
    assert_eq!(disk.install("2", true), Outcome::AfterRestart);
    assert_eq!(disk.install("3", true), Outcome::AfterRestart);
    assert_eq!((disk.library().as_deref(), disk.titles()), (Some("1"), vec!["Демо 1".to_owned()]));
    disk.restart();
    assert_eq!((disk.library().as_deref(), disk.titles()), (Some("3"), vec!["Демо 3".to_owned()]));
    assert!(!disk.root.join("plugins/demo/only-in-1").exists(), "nothing of the old one stays");
    disk.restart();
    assert_eq!(disk.titles(), ["Демо 3"]);
}

#[test]
fn a_loaded_plugin_is_deleted_at_the_next_start() {
    let disk = Disk::new("delete");
    disk.install("1", false);
    // With an update that waits.
    disk.install("2", true);
    disk.store.uninstall("demo", true).unwrap();
    assert!(disk.titles().is_empty(), "out of sight at once");
    assert!(disk.library().is_some(), "but still in use");
    // Unless it is installed again before.
    disk.install("3", true);
    disk.restart();
    assert_eq!(disk.titles(), ["Демо 3"]);

    disk.store.uninstall("demo", true).unwrap();
    disk.restart();
    assert_eq!(disk.library(), None);
    // The next one is not deleted along with it.
    disk.install("4", false);
    disk.restart();
    assert_eq!(disk.titles(), ["Демо 4"]);
}

#[test]
fn what_was_cut_short_is_not_installed() {
    let disk = Disk::new("cut");
    disk.install("1", false);
    fs::create_dir_all(disk.root.join("plugins/.incoming/other.part")).unwrap();
    disk.restart();
    assert_eq!(disk.titles(), ["Демо 1"]);
    assert!(!disk.root.join("plugins/other").exists() && !disk.root.join("plugins/other.part").exists());
}

#[test]
fn a_plugin_put_there_by_hand_has_only_a_name() {
    let disk = Disk::new("hand");
    let own = disk.root.join("plugins/mine");
    fs::create_dir_all(&own).unwrap();
    fs::write(own.join(PLUGIN_FILE), "").unwrap();
    fs::create_dir_all(disk.root.join("plugins/no-library")).unwrap();
    assert_eq!(disk.titles(), ["mine"]);
    assert_eq!(disk.store.version("mine").as_deref(), Some("no version"));
}
