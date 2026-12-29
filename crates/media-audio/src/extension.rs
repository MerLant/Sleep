//! Every node the user can put into the pipeline: built-in ones and those of
//! loaded plugins.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use sleep_plugin::raw::RawPlugin;
use sleep_plugin::{Control, Node, Param, Place, Track};

use crate::nodes::{Clarity, Gate, RnNoise};
use crate::plugin::{self, Described, External};

/// Parameter values by id. Missing ones take their defaults; a switch is 0 or 1.
pub type Values = BTreeMap<String, f32>;

enum Make {
    BuiltIn(fn() -> Box<dyn Node>),
    Plugin(&'static RawPlugin, PathBuf),
}

// SAFETY: descriptions are read-only, and the interface lets `create` run on
// any thread.
unsafe impl Send for Make {}
unsafe impl Sync for Make {}

pub struct Extension {
    /// Identifies the extension in settings; never changes.
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    pub place: Place,
    pub max_channels: u32,
    pub params: &'static [Param],
    /// Extensions of the files the user can add; empty if it takes none.
    pub file_types: &'static [&'static str],
    pub on_by_default: Option<Track>,
    /// Folder name of the plugin it came from.
    pub plugin: Option<&'static str>,
    make: Make,
}

/// An extension that is switched on.
#[derive(Debug, Clone, PartialEq)]
pub struct Active {
    pub id: String,
    pub values: Values,
}

pub const RNNOISE: &str = "rn_noise";
pub const GATE: &str = "gate";
pub const CLARITY: &str = "clarity";

static BUILT_IN: [Extension; 3] = [
    Extension {
        id: RNNOISE,
        name: "RNNoise",
        about: "Лёгкое подавление шума, задержка 10 мс",
        place: Place::BeforeGate,
        max_channels: 1,
        params: &[],
        file_types: &[],
        on_by_default: Some(Track::Microphone),
        plugin: None,
        make: Make::BuiltIn(|| Box::new(RnNoise::new())),
    },
    Extension {
        id: GATE,
        name: "Только голос",
        about: "Передаёт звук, пока вы говорите. Без него микрофон открыт всегда",
        place: Place::Anywhere,
        max_channels: 2,
        params: &[],
        file_types: &[],
        on_by_default: Some(Track::Microphone),
        plugin: None,
        make: Make::BuiltIn(|| Box::new(Gate::default())),
    },
    Extension {
        id: CLARITY,
        name: "Разборчивость",
        about: "Убирает гул и бубнёж, подчёркивает согласные",
        place: Place::BeforeGate,
        max_channels: 1,
        params: &[Param {
            id: "strength",
            name: "Сила",
            initial: 50.0,
            control: Control::Range { min: 0.0, max: 100.0, step: 10.0, unit: "%" },
        }],
        file_types: &[],
        on_by_default: Some(Track::Voices),
        plugin: None,
        make: Make::BuiltIn(|| Box::new(Clarity::new())),
    },
];

/// Plugins stay loaded until the client exits.
static LOADED: RwLock<Vec<&'static Extension>> = RwLock::new(vec![]);

/// Built-in extensions, then those of plugins.
pub fn extensions() -> Vec<&'static Extension> {
    let loaded = LOADED.read().unwrap_or_else(|e| e.into_inner());
    BUILT_IN.iter().chain(loaded.iter().copied()).collect()
}

/// Loads the plugin in `directory` into this process, which runs its code
/// with all of our rights. Loading it again does nothing. Returns whether it
/// has any nodes.
pub fn load_plugin(directory: &Path) -> Result<bool, String> {
    let folder = directory.file_name().and_then(|n| n.to_str()).ok_or("непонятное имя папки")?;
    let mut loaded = LOADED.write().unwrap_or_else(|e| e.into_inner());
    if loaded.iter().any(|e| e.plugin == Some(folder)) {
        return Ok(true);
    }
    // Opened once nothing can go wrong with the name, and under the lock, so
    // that no library is loaded twice.
    let described = plugin::open(directory)?;
    let any = !described.is_empty();
    register(&mut loaded, described, folder, directory)?;
    Ok(any)
}

fn register(
    loaded: &mut Vec<&'static Extension>,
    described: Vec<Described>,
    folder: &str,
    directory: &Path,
) -> Result<(), String> {
    let folder: &'static str = folder.to_owned().leak();
    let mut new: Vec<&'static Extension> = vec![];
    for described in described {
        if BUILT_IN.iter().chain(loaded.iter().chain(&new).copied()).any(|e| e.id == described.id) {
            return Err(format!("id «{}» уже занят", described.id));
        }
        new.push(Box::leak(Box::new(Extension {
            id: described.id,
            name: described.name,
            about: described.about,
            place: described.place,
            max_channels: described.max_channels,
            params: described.params,
            file_types: described.file_types,
            on_by_default: described.on_by_default,
            plugin: Some(folder),
            make: Make::Plugin(described.raw, directory.to_owned()),
        })));
    }
    loaded.extend(new);
    Ok(())
}

/// Adds plugins that are part of the test binary.
#[cfg(test)]
pub fn register_for_test(described: Vec<Described>) {
    register(&mut LOADED.write().unwrap(), described, "test", Path::new("/")).unwrap();
}

impl Extension {
    pub fn find(id: &str) -> Option<&'static Self> {
        extensions().into_iter().find(|e| e.id == id)
    }

    /// Received voices have been through the gate of their sender, and what
    /// belongs after a gate brings sounds of its own: neither is for them.
    pub fn fits(&self, track: Track) -> bool {
        track == Track::Microphone || (self.id != GATE && self.place != Place::AfterGate)
    }

    /// Every parameter's value in declared order.
    pub(crate) fn values(&self, values: &Values) -> Vec<f32> {
        self.params.iter().map(|p| p.repair(values.get(p.id).copied())).collect()
    }

    /// Asks the plugin whether a file is of use to it. May be slow.
    pub fn check_file(&self, path: &Path) -> Result<(), String> {
        match &self.make {
            Make::BuiltIn(_) => Ok(()),
            Make::Plugin(raw, _) => plugin::check_file(raw, path),
        }
    }

    pub(crate) fn is_built_in(&self) -> bool {
        matches!(self.make, Make::BuiltIn(_))
    }

    pub(crate) fn create(&self) -> Result<Box<dyn Node>, String> {
        match &self.make {
            Make::BuiltIn(make) => Ok(make()),
            Make::Plugin(raw, directory) => Ok(Box::new(External::create(raw, directory)?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_values_are_repaired() {
        crate::testing::install();
        let beeper = Extension::find(crate::testing::BEEPER).unwrap();
        let read = |v: f32| beeper.values(&Values::from([("level".into(), v), ("monitor".into(), v)]));
        assert_eq!(read(70.0), [70.0, 1.0]);
        assert_eq!(read(900.0), [100.0, 1.0]);
        assert_eq!(read(f32::NAN), [50.0, 1.0]);
        assert_eq!(read(-1.0), [0.0, 1.0]);
        assert_eq!(beeper.values(&Values::new()), [50.0, 1.0]);
    }
}
