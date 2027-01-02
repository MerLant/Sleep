//! Real libraries, opened the way users' plugins are.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use sleep_plugin::events::Listener;
use sleep_plugin::state::State;
use sleep_plugin::ui::{Input, Part, Place};
use sleep_plugin::{Client, PLUGIN_FILE};
use sleep_plugin_host::loader;
use sleep_plugin_host::loader::Owned;

/// Builds an example of `sleep-plugin`, and puts it into a folder of its own, as if the
/// user had installed it.
fn install(name: &str) -> PathBuf {
    let target = Path::new(env!("CARGO_TARGET_TMPDIR")).parent().unwrap();
    let mut cargo = Command::new(env!("CARGO"));
    cargo.args(["build", "--quiet", "-p", "sleep-plugin", "--example", name, "--target-dir"]).arg(target);
    assert!(cargo.current_dir(env!("CARGO_MANIFEST_DIR")).status().unwrap().success());
    let file = format!("{}{name}{}", std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
    let dir = std::env::temp_dir().join(format!("sleep-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(target.join("debug/examples").join(file), dir.join(PLUGIN_FILE)).unwrap();
    dir
}

#[test]
fn a_plugin_that_only_draws_is_loaded() {
    let dir = install("paint");
    let plugin = loader::load(&dir).unwrap();
    assert!(std::ptr::eq(plugin, loader::load(&dir).unwrap()));
    assert!(loader::is_in_memory(&plugin.folder));
    let listener = Listener::new(|_| {});
    let client = Client::new(listener.events(), dir.clone(), dir.clone());
    client.set_state(Arc::new(State::default()));
    let mut running = Owned::new(plugin, || (plugin.exports.open)(client)).unwrap();
    let page = |parts: Vec<Part>| parts.into_iter().find(|p| matches!(p.place, Place::Page { .. })).unwrap().view;
    let before = page(running.run(|p| Ok(p.view())).unwrap());
    running.tell(|p| p.input("size", Input::Value(20.0)));
    // What was made by the library outlives the call, and is freed here.
    assert!(before != page(running.run(|p| Ok(p.view())).unwrap()));
    drop((before, running));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Compiles something that may not be a plugin at all.
fn compile(name: &str, source: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sleep-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let code = dir.join("code.rs");
    std::fs::write(&code, source).unwrap();
    let mut rustc = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()));
    rustc.args(["--edition", "2024", "--crate-type", "cdylib", "--crate-name", "other", "-o"]);
    rustc.arg(dir.join(PLUGIN_FILE)).arg(&code).current_dir(env!("CARGO_MANIFEST_DIR"));
    assert!(rustc.status().unwrap().success());
    dir
}

#[test]
fn what_is_no_plugin_of_this_version_is_refused() {
    let old = "#[unsafe(no_mangle)] pub static SLEEP_PLUGIN: [u64; 8] = [0; 8];";
    for (name, source, expected) in [("old", old, "rebuilt"), ("foreign", "", "this is not a Sleep plugin")]
    {
        let dir = compile(name, source);
        let refused = |result: Result<&loader::Plugin, String>| result.err().unwrap();
        assert!(refused(loader::load(&dir)).contains(expected));
        // It is in memory all the same, and is refused again.
        let folder = dir.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(loader::is_in_memory(&folder) && loader::loaded(&[folder]).is_empty());
        assert!(refused(loader::load(&dir)).contains(expected));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_file_that_does_not_open_can_be_replaced() {
    assert!(loader::load(Path::new("/nowhere/missing")).is_err());
    assert!(!loader::is_in_memory("missing") && loader::loaded(&["missing".into()]).is_empty());
}
