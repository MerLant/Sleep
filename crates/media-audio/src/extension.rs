//! Every node the user can wire up: built-in ones and those of
//! loaded plugins.

use std::collections::BTreeMap;
use std::sync::RwLock;

use sleep_plugin::{Control, MONO, Node, Param, Plugin, Ports, Source, loader};

use crate::nodes::{Clarity, RnNoise};
use crate::plugin::{self, External};

/// Parameter values by id. Missing ones take their defaults; a switch is 0 or 1.
pub type Values = BTreeMap<String, f32>;

enum Make {
    BuiltIn(fn() -> Box<dyn Node>),
    Plugin(&'static loader::Plugin, &'static Plugin),
}

pub struct Extension {
    /// Identifies the extension in settings; never changes.
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    pub inputs: Ports,
    pub outputs: Ports,
    pub params: &'static [Param],
    /// Folder name of the plugin it came from.
    pub plugin: Option<&'static str>,
    make: Make,
}

pub const RNNOISE: &str = "rn_noise";
pub const CLARITY: &str = "clarity";

static BUILT_IN: [Extension; 2] = [
    Extension {
        id: RNNOISE,
        name: "RNNoise",
        about: "Лёгкое подавление шума, задержка 10 мс",
        inputs: MONO,
        outputs: MONO,
        params: &[],
        plugin: None,
        make: Make::BuiltIn(|| Box::new(RnNoise::new())),
    },
    Extension {
        id: CLARITY,
        name: "Разборчивость",
        about: "Убирает гул и бубнёж, подчёркивает согласные",
        inputs: MONO,
        outputs: MONO,
        params: &[Param {
            id: "strength",
            name: "Сила",
            initial: 50.0,
            control: Control::Range { min: 0.0, max: 100.0, step: 10.0, unit: "%" },
        }],
        plugin: None,
        make: Make::BuiltIn(|| Box::new(Clarity::new())),
    },
];

/// The nodes of plugins, which stay loaded until the client exits.
static LOADED: RwLock<Vec<&'static Extension>> = RwLock::new(vec![]);

/// Built-in extensions, then those of plugins.
pub fn extensions() -> Vec<&'static Extension> {
    let loaded = LOADED.read().unwrap_or_else(|e| e.into_inner());
    BUILT_IN.iter().chain(loaded.iter().copied()).collect()
}

/// Offers the nodes of a plugin, if it has any. Doing it again changes nothing.
pub fn add_nodes(plugin: &'static loader::Plugin) -> Result<(), String> {
    let mut loaded = LOADED.write().unwrap_or_else(|e| e.into_inner());
    if loaded.iter().any(|e| e.plugin == Some(&plugin.folder)) {
        return Ok(());
    }
    let mut new: Vec<&'static Extension> = vec![];
    for described in plugin.exports.nodes {
        plugin::check(described)?;
        if BUILT_IN.iter().chain(loaded.iter().chain(&new).copied()).any(|e| e.id == described.id) {
            return Err(format!("id «{}» уже занят", described.id));
        }
        new.push(Box::leak(Box::new(Extension {
            id: described.id,
            name: described.name,
            about: described.about,
            inputs: described.inputs,
            outputs: described.outputs,
            params: described.params,
            plugin: Some(&plugin.folder),
            make: Make::Plugin(plugin, described),
        })));
    }
    loaded.extend(new);
    Ok(())
}

impl Extension {
    pub fn find(id: &str) -> Option<&'static Self> {
        extensions().into_iter().find(|e| e.id == id)
    }

    /// Every parameter's value in declared order.
    pub fn values(&self, values: &Values) -> Vec<f32> {
        self.params.iter().map(|p| p.repair(values.get(p.id).copied())).collect()
    }

    pub(crate) fn is_built_in(&self) -> bool {
        matches!(self.make, Make::BuiltIn(_))
    }

    pub(crate) fn create(&self, source: Source) -> Result<Box<dyn Node>, String> {
        match &self.make {
            Make::BuiltIn(make) => Ok(make()),
            Make::Plugin(plugin, described) => Ok(Box::new(External::create(plugin, described, source)?)),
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
        let read = |v: f32| beeper.values(&Values::from([("level".into(), v)]));
        assert_eq!(read(70.0), [70.0]);
        assert_eq!(read(900.0), [100.0]);
        assert_eq!(read(f32::NAN), [50.0]);
        assert_eq!(read(-1.0), [0.0]);
        assert_eq!(beeper.values(&Values::new()), [50.0]);
    }
}
