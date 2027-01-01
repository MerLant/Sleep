//! Every node the user can wire up: built-in ones and those of
//! loaded plugins.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, LazyLock, RwLock};

use sleep_plugin::sound::{Control, Kind, MAX_PORTS, MONO, MONO_OR_STEREO, Node, Param, STEREO, Source};

use crate::graph::{PEOPLE, ROOM, STREAMS};
use crate::nodes::{Clarity, Edge, RnNoise};

/// Parameter values by id. Missing ones take their defaults; a switch is 0 or 1.
pub type Values = BTreeMap<String, f32>;

type Create = dyn Fn(&'static Kind, Source) -> Result<Box<dyn Node>, String> + Send + Sync;

pub struct Extension {
    kind: &'static Kind,
    /// Folder name of the plugin it came from.
    pub plugin: Option<&'static str>,
    create: Arc<Create>,
}

impl Deref for Extension {
    type Target = Kind;

    fn deref(&self) -> &Kind {
        self.kind
    }
}

pub const RNNOISE: &str = "rn_noise";
pub const CLARITY: &str = "clarity";
/// Of a [`ROOM`] node: it sends in mono while the user speaks. Otherwise in stereo, and whenever
/// there is a sound.
pub const ONLY_SPEECH: Param =
    Param { id: "only_speech", name: "Только речь", initial: 1.0, control: Control::Switch };

/// Of a [`ROOM`] node: only those get it who watch what the user shows.
pub const ON_REQUEST: Param =
    Param { id: "on_request", name: "Только зрителям", initial: 0.0, control: Control::Switch };

/// Where sound comes into the graph or leaves it.
const EDGE: Kind = Kind {
    id: "",
    name: "",
    about: "",
    inputs: &[],
    outputs: &[],
    params: &[],
    recorded: false,
    create: |_, _| Ok(Box::new(Edge)),
};

static BUILT_IN: &[Kind] = &[
    Kind { id: PEOPLE, name: "Собеседники", about: "Каждый отдельно", outputs: MONO, ..EDGE },
    Kind {
        id: STREAMS,
        name: "Стримы",
        about: "Всё, что не голос: звук экрана, саундпад. Каждый отдельно",
        outputs: STEREO,
        ..EDGE
    },
    Kind {
        id: ROOM,
        name: "Выход",
        about: "Отдельный звук в канал: у остальных для него своя громкость",
        inputs: MONO_OR_STEREO,
        params: &[ONLY_SPEECH, ON_REQUEST],
        ..EDGE
    },
    Kind {
        id: RNNOISE,
        name: "RNNoise",
        about: "Лёгкое подавление шума, задержка 10 мс",
        inputs: MONO,
        outputs: MONO,
        params: &[],
        recorded: false,
        create: |_, _| Ok(Box::new(RnNoise::new())),
    },
    Kind {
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
        recorded: false,
        create: |_, _| Ok(Box::new(Clarity::new())),
    },
];

/// Those of plugins stay loaded until the client exits.
static ALL: LazyLock<RwLock<Vec<&'static Extension>>> = LazyLock::new(|| {
    let create: Arc<Create> = Arc::new(|kind, source| (kind.create)("".as_ref(), source));
    let new = |kind| &*Box::leak(Box::new(Extension { kind, plugin: None, create: create.clone() }));
    RwLock::new(BUILT_IN.iter().map(new).collect())
});

/// Built-in extensions, then those of plugins.
pub fn extensions() -> Vec<&'static Extension> {
    ALL.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn check(kind: &Kind) -> Result<(), String> {
    if kind.inputs.len().max(kind.outputs.len()) > MAX_PORTS || (kind.inputs.is_empty() && kind.outputs.is_empty()) {
        return Err("плагин неверно указал число входов и выходов".into());
    }
    let usable = |control| match control {
        Control::Switch | Control::Choice { .. } => true,
        Control::Range { min, max, step, .. } => min < max && step > 0.0,
    };
    if !kind.params.iter().all(|p| usable(p.control)) {
        return Err("плагин неверно описал параметр".into());
    }
    let id = kind.id;
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    if id.is_empty() || !id.bytes().all(plain) {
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
    let mut all = ALL.write().unwrap_or_else(|e| e.into_inner());
    let mut new: Vec<&'static Extension> = vec![];
    for kind in kinds {
        check(kind)?;
        match all.iter().chain(&new).find(|e| e.id == kind.id) {
            Some(known) if known.plugin == Some(plugin) => continue,
            Some(_) => return Err(format!("id «{}» уже занят", kind.id)),
            None => {}
        }
        new.push(Box::leak(Box::new(Extension { kind, plugin: Some(plugin), create: create.clone() })));
    }
    all.extend(new);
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

    pub(crate) fn create(&self, source: Source) -> Result<Box<dyn Node>, String> {
        (self.create)(self.kind, source)
    }
}
