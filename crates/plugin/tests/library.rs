//! A real library, opened the way users' plugins are.

use std::path::{Path, PathBuf};

use sleep_plugin::{Block, CHUNK, PLUGIN_FILE, loader};

/// Cargo builds the examples together with the tests.
fn example(name: &str) -> PathBuf {
    let file = format!("{}{name}{}", std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
    let test = std::env::current_exe().unwrap();
    let mut places = test.ancestors().map(|folder| folder.join("examples").join(&file));
    places.find(|path| path.is_file()).expect("cargo builds it")
}

#[test]
fn a_library_is_loaded_and_its_panics_stay_inside() {
    let dir = std::env::temp_dir().join(format!("sleep-plugin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(example("gain"), dir.join(PLUGIN_FILE)).unwrap();
    let plugin = loader::load(&dir).unwrap();
    assert!(std::ptr::eq(plugin, loader::load(&dir).unwrap()));
    assert!(loader::is_in_memory(&plugin.folder));
    // Windows keeps the file of a loaded library.
    assert!(std::fs::remove_dir_all(&dir).is_ok() || cfg!(windows));

    let [gain] = plugin.exports.nodes else { panic!("one node") };
    assert_eq!((gain.name, gain.params[0].id), ("Усиление", "gain"));
    let mut node = plugin.run(|| (gain.create)(Path::new("/"))).unwrap();
    node.configure(&[6.0]);
    let mut block = Block::mono([0.1; CHUNK], 0.0);
    node.process(&mut block).unwrap();
    assert!(block.samples[0].iter().all(|s| (s - 0.19953).abs() < 1e-4));

    // It relies on getting a value. Its panic is not one of ours: outside of
    // `run` it would abort the process.
    let refused = plugin.run(|| {
        node.configure(&[]);
        Ok(())
    });
    assert!(refused.unwrap_err().contains("паника"));
    node.process(&mut block).unwrap();
}
