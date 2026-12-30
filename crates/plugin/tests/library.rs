//! A real library, opened the way users' plugins are.

use std::path::{Path, PathBuf};

use sleep_plugin::events::Listener;
use sleep_plugin::ui::{App, Client, Input, Place, Setup};
use sleep_plugin::{Block, CHUNK, MONO, PLUGIN_FILE, Source, loader};

/// Cargo builds the examples together with the tests.
fn example(name: &str) -> PathBuf {
    let file = format!("{}{name}{}", std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
    let test = std::env::current_exe().unwrap();
    let mut places = test.ancestors().map(|folder| folder.join("examples").join(&file));
    places.find(|path| path.is_file()).expect("cargo builds it")
}

/// Puts it into a folder of its own, as if the user had installed it.
fn install(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sleep-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(example(name), dir.join(PLUGIN_FILE)).unwrap();
    dir
}

#[test]
fn a_plugin_that_only_draws_is_loaded() {
    let dir = install("paint");
    let plugin = loader::load(&dir).unwrap();
    let listener = Listener::new(|_| {});
    let setup = Setup { directory: dir.clone(), data: dir.clone(), client: Client::new(listener.events()) };
    let mut ui = plugin.run(|| (plugin.exports.ui.unwrap())(setup)).unwrap();
    let page = |parts: Vec<sleep_plugin::ui::Part>| {
        parts.into_iter().find(|p| matches!(p.place, Place::Page { .. })).unwrap().view
    };
    let before = page(plugin.run(|| Ok(ui.view(&App::default()))).unwrap());
    plugin.tell(|| ui.input("size", Input::Value(20.0), &App::default()));
    // What was made by the library outlives the call, and is freed here.
    assert!(before != page(plugin.run(|| Ok(ui.view(&App::default()))).unwrap()));
    drop(before);
    plugin.tell(|| drop(ui));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_library_is_loaded_and_its_panics_stay_inside() {
    let dir = install("gain");
    let plugin = loader::load(&dir).unwrap();
    assert!(std::ptr::eq(plugin, loader::load(&dir).unwrap()));
    assert!(loader::is_in_memory(&plugin.folder));
    // Windows keeps the file of a loaded library.
    assert!(std::fs::remove_dir_all(&dir).is_ok() || cfg!(windows));

    let [gain] = plugin.exports.nodes else { panic!("one node") };
    assert_eq!((gain.inputs, gain.outputs), (MONO, MONO));
    assert_eq!((gain.name, gain.params[0].id), ("Усиление", "gain"));
    let mut node = plugin.run(|| (gain.create)(Path::new("/"), Source::Microphone)).unwrap();
    node.configure(&[6.0]);
    let mut output = [[0.0; CHUNK]];
    let mut block = Block { inputs: &[[0.1; CHUNK]], outputs: &mut output, speech: 0.0 };
    node.process(&mut block).unwrap();
    assert!(block.outputs[0].iter().all(|s| (s - 0.19953).abs() < 1e-4));

    // It relies on getting a value. Its panic is not one of ours: outside of
    // `run` it would abort the process.
    let refused = plugin.run(|| {
        node.configure(&[]);
        Ok(())
    });
    assert!(refused.unwrap_err().contains("паника"));
    node.process(&mut block).unwrap();
}
