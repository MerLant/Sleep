//! Every node the user can wire up: built-in ones and those of
//! loaded plugins.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use sleep_plugin::sound::{Control, Kind, MAX_PORTS, MONO, Node, Param, Ports, Source};

use crate::graph::{ENDS, SOURCES};
use crate::nodes::{Clarity, RnNoise};

/// Parameter values by id. Missing ones take their defaults; a switch is 0 or 1.
pub type Values = BTreeMap<String, f32>;

type Create = dyn Fn(&'static Kind, Source) -> Result<Box<dyn Node>, String> + Send + Sync;

enum Make {
    BuiltIn(fn() -> Box<dyn Node>),
    Plugin(&'static Kind, Arc<Create>),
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

fn check(kind: &Kind) -> Result<(), String> {
    if kind.inputs.len().max(kind.outputs.len()) > MAX_PORTS || (kind.inputs.is_empty() && kind.outputs.is_empty()) {
        return Err("плагин неверно указал число входов и выходов".into());
    }
    let usable = |control| match control {
        Control::Switch => true,
        Control::Range { min, max, step, .. } => min < max && step > 0.0,
    };
    if !kind.params.iter().all(|p| usable(p.control)) {
        return Err("плагин неверно описал параметр".into());
    }
    let id = kind.id;
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    if id.is_empty() || !id.bytes().all(plain) || SOURCES.contains(&id) || ENDS.contains(&id) {
        return Err(format!("у плагина неверный id «{id}»"));
    }
    Ok(())
}

/// Adds the nodes that a plugin offers, to be made with `create`; what that makes must not
/// panic. All of them or none. Those that are there already stay as they are.
pub fn add_nodes(
    plugin: &'static str,
    kinds: &'static [Kind],
    create: impl Fn(&'static Kind, Source) -> Result<Box<dyn Node>, String> + Send + Sync + 'static,
) -> Result<(), String> {
    let create: Arc<Create> = Arc::new(create);
    let mut loaded = LOADED.write().unwrap_or_else(|e| e.into_inner());
    let mut new: Vec<&'static Extension> = vec![];
    for kind in kinds {
        check(kind)?;
        match BUILT_IN.iter().chain(loaded.iter().chain(&new).copied()).find(|e| e.id == kind.id) {
            Some(known) if known.plugin == Some(plugin) => continue,
            Some(_) => return Err(format!("id «{}» уже занят", kind.id)),
            None => {}
        }
        new.push(Box::leak(Box::new(Extension {
            id: kind.id,
            name: kind.name,
            about: kind.about,
            inputs: kind.inputs,
            outputs: kind.outputs,
            params: kind.params,
            plugin: Some(plugin),
            make: Make::Plugin(kind, create.clone()),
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
            Make::Plugin(kind, create) => create(kind, source),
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

    #[test]
    fn an_id_is_taken_once() {
        const KIND: Kind = Kind {
            id: "taken",
            name: "",
            about: "",
            inputs: MONO,
            outputs: MONO,
            params: &[],
            create: |_, _| Err("не нужно".into()),
        };
        let add = |plugin, kinds| add_nodes(plugin, kinds, |_, _| Err("не нужно".into()));
        assert_eq!(add("first", &[KIND]), Ok(()));
        // Again, with something new.
        assert_eq!(add("first", &[KIND, Kind { id: "later", ..KIND }]), Ok(()));
        assert!(Extension::find("later").is_some());
        assert!(add("second", &[Kind { id: "free", ..KIND }, KIND]).unwrap_err().contains("занят"));
        assert!(Extension::find("free").is_none());
        assert!(add("wrong", &[Kind { id: "../up", ..KIND }]).unwrap_err().contains("неверный id"));
        const STEP: Control = Control::Range { min: 0.0, max: 1.0, step: 0.0, unit: "" };
        const PARAM: Param = Param { id: "step", name: "", initial: 0.0, control: STEP };
        let wrong: &'static [Kind] = &[
            Kind { id: ENDS[0], ..KIND },
            Kind { inputs: &[], outputs: &[], ..KIND },
            Kind { id: "never", params: &[PARAM], ..KIND },
        ];
        assert!(wrong.iter().all(|kind| check(kind).is_err()));
    }
}
