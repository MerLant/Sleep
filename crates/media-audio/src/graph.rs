//! What the nodes of a [graph](sleep_graph) are when it carries sound. To the graph
//! itself the microphone or the speakers are nodes like any other; that sound comes from
//! the [`SOURCES`] and ends in the [`ENDS`] is known only here.
//!
//! Voices are not mixed on the way: what comes from different [`Track`]s, and from
//! different people, goes through copies of the nodes of its own.

use serde::{Deserialize, Serialize};

use sleep_graph::{Node, Refusal};
pub use sleep_graph::{Port, Wire};
use sleep_plugin::sound::MAX_PORTS;

use crate::extension::{CLARITY, Extension, RNNOISE, Values, extensions};

pub const MICROPHONE: &str = "in";
/// The voices of the others.
pub const PEOPLE: &str = "people";
/// What they play beside their voices.
pub const PEOPLE_SOUNDS: &str = "people_sounds";
pub const SOURCES: [&str; 3] = [MICROPHONE, PEOPLE, PEOPLE_SOUNDS];

/// The channel in which the voice goes to the room.
pub const VOICE: &str = "out";
/// The other channel to the room. Every listener sets its volume apart from the voice.
pub const SOUNDS: &str = "sounds";
pub const SPEAKERS: &str = "speakers";
pub const ENDS: [&str; 3] = [VOICE, SOUNDS, SPEAKERS];

/// Where sound comes from. Every track runs on its own the nodes that it reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Track {
    /// With the nodes that bring sound of their own.
    Microphone,
    /// One for each of the others.
    Voices,
    /// One for each of them as well.
    Sounds,
}

impl Track {
    pub fn source(self) -> &'static str {
        match self {
            Self::Microphone => MICROPHONE,
            Self::Voices => PEOPLE,
            Self::Sounds => PEOPLE_SOUNDS,
        }
    }
}

/// A node with its parameters. One that is off is not in the graph and has no wires; it
/// only remembers its parameters. Of a graph that runs, nodes may be off where they
/// stand: what goes into them comes out as it is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Slot {
    /// Unique in the graph; wires refer to it.
    pub id: String,
    /// The id of the extension, if it differs: the user may add one more than once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub of: Option<String>,
    pub on: bool,
    #[serde(default)]
    pub values: Values,
}

impl Slot {
    pub fn kind(&self) -> &str {
        self.of.as_deref().unwrap_or(&self.id)
    }

    pub fn extension(&self) -> Option<&'static Extension> {
        Extension::find(self.kind())
    }
}

/// Nodes whose plugin is not loaded stay in here, and let everything through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Graph {
    pub wires: Vec<Wire>,
    pub nodes: Vec<Slot>,
}

impl Default for Graph {
    /// Light noise suppression for the user's own voice, and an equaliser for the others.
    fn default() -> Self {
        let mut new = Self::plain();
        for (kind, from, to) in [(RNNOISE, MICROPHONE, VOICE), (CLARITY, PEOPLE, SPEAKERS)] {
            let node = new.add(kind);
            new.put_into(&node, &Wire::between(from, to));
        }
        new
    }
}

impl Graph {
    /// Everything goes straight through.
    pub fn plain() -> Self {
        let wires = [(MICROPHONE, VOICE), (PEOPLE, SPEAKERS), (PEOPLE_SOUNDS, SPEAKERS)];
        Self { wires: wires.map(|(from, to)| Wire::between(from, to)).into(), nodes: vec![] }
    }

    pub fn slot(&self, id: &str) -> Option<&Slot> {
        self.nodes.iter().find(|s| s.id == id)
    }

    pub fn slot_mut(&mut self, id: &str) -> Option<&mut Slot> {
        self.nodes.iter_mut().find(|s| s.id == id)
    }

    /// All that the graph itself gets to know: how many inputs and outputs there are.
    fn bare(&self) -> Vec<Node> {
        let node = |id: &str, inputs, outputs| Node { id: id.into(), inputs, outputs };
        let slots = self.nodes.iter().map(|slot| {
            // It may have had any if the plugin is missing.
            let any = (MAX_PORTS, MAX_PORTS);
            let (inputs, outputs) = slot.extension().map_or(any, |e| (e.inputs.len(), e.outputs.len()));
            node(&slot.id, inputs as u32, outputs as u32)
        });
        let sources = SOURCES.iter().map(|id| node(id, 0, 1));
        sources.chain(ENDS.iter().map(|id| node(id, 1, 0))).chain(slots).collect()
    }

    fn change<T>(&mut self, change: impl FnOnce(&mut sleep_graph::Graph) -> T) -> T {
        let mut bare = sleep_graph::Graph { nodes: self.bare(), wires: std::mem::take(&mut self.wires) };
        let result = change(&mut bare);
        self.wires = bare.wires;
        result
    }

    /// These nodes, and all that something of theirs gets to.
    pub fn after<'a>(&'a self, from: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        sleep_graph::after(&self.wires, from)
    }

    pub fn reaches(&self, from: &str, to: &str) -> bool {
        self.after([from]).contains(&to)
    }

    pub fn connect(&mut self, wire: Wire) -> Result<(), &'static str> {
        if self.wires.contains(&wire) {
            return Ok(());
        }
        self.change(|g| g.connect(wire)).map_err(|refusal| match refusal {
            Refusal::NoSuchPort => "Такого входа или выхода нет",
            Refusal::Circle => "Так звук пошёл бы по кругу",
        })?;
        if self.sends_others_back() {
            self.wires.pop();
            return Err("Звук собеседников нельзя отправить обратно в комнату");
        }
        Ok(())
    }

    fn sends_others_back(&self) -> bool {
        let others = self.after([PEOPLE, PEOPLE_SOUNDS]);
        others.contains(&VOICE) || others.contains(&SOUNDS)
    }

    pub fn disconnect(&mut self, wire: &Wire) {
        self.wires.retain(|w| w != wire);
    }

    /// Adds a node without wires and returns its id. If one of the kind has been removed
    /// before, it comes back with its parameters.
    pub fn add(&mut self, kind: &str) -> String {
        if let Some(slot) = self.nodes.iter_mut().find(|s| !s.on && s.kind() == kind) {
            slot.on = true;
            return slot.id.clone();
        }
        let mut id = kind.to_owned();
        let mut n = 2;
        while self.slot(&id).is_some() {
            id = format!("{kind}-{n}");
            n += 1;
        }
        let of = (id != kind).then(|| kind.to_owned());
        self.nodes.push(Slot { id: id.clone(), of, on: true, values: Values::new() });
        id
    }

    /// Moves a node into a wire, see [`sleep_graph::Graph::put_into`].
    pub fn put_into(&mut self, node: &str, wire: &Wire) {
        self.change(|g| g.put_into(node, wire));
    }

    /// Drops what cannot be, and wires up nodes that bring sound of their own, the first
    /// time they are seen: until then a plugin like that would do nothing.
    pub fn complete(&mut self) {
        let mut seen: std::collections::HashSet<_> = SOURCES.into_iter().chain(ENDS).map(str::to_owned).collect();
        self.nodes.retain(|s| seen.insert(s.id.clone()));
        let off: Vec<_> = self.nodes.iter().filter(|s| !s.on).map(|s| s.id.clone()).collect();
        self.change(|g| off.iter().for_each(|node| g.take_out(node)));
        self.check_wires();
        for extension in extensions().into_iter().filter(|e| e.inputs.is_empty()) {
            if self.nodes.iter().all(|s| s.kind() != extension.id) {
                let id = self.add(extension.id);
                self.bring(&id);
            }
        }
    }

    /// To the others beside the voice, and to the user.
    pub fn bring(&mut self, node: &str) {
        for end in [SOUNDS, SPEAKERS] {
            let _ = self.connect(Wire::between(node, end));
        }
    }

    /// Settings may have been edited by hand, and a plugin may have fewer ports now.
    pub(crate) fn check_wires(&mut self) {
        for wire in std::mem::take(&mut self.wires) {
            let _ = self.connect(wire);
        }
    }

    /// Takes a node out of the graph. Its parameters are kept, for one of each kind.
    pub fn remove(&mut self, node: &str) {
        self.change(|g| g.take_out(node));
        let Some(kind) = self.slot(node).map(|s| s.kind().to_owned()) else { return };
        let known = Extension::find(&kind).is_some();
        self.nodes.retain(|s| if s.id == node { known } else { s.on || s.kind() != kind });
        if let Some(slot) = self.slot_mut(node) {
            slot.on = false;
        }
    }
}
