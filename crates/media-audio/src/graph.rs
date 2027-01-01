//! What the nodes of a [graph](sleep_graph) are when it carries sound. The microphone, the
//! speakers, which a plugin brings, and the exits to the room are nodes like any other, and there may be several of
//! a kind.
//!
//! Voices are not mixed on the way: what comes from different [`Track`]s, and from
//! different people, goes through copies of the nodes of its own.

use serde::{Deserialize, Serialize};

use sleep_graph::{Node, Refusal};
pub use sleep_graph::{Port, Wire};
use sleep_plugin::sound::{Kind, MAX_PORTS, Param};

use crate::extension::{CLARITY, Extension, ON_REQUEST, ONLY_SPEECH, RNNOISE, Values};

pub const MICROPHONE: &str = "in";
/// The voices of the others: what leaves the exits that their microphones get to.
pub const PEOPLE: &str = "people";
/// Everything else that they send.
pub const STREAMS: &str = "streams";
/// An exit: a track of its own for the others.
pub const ROOM: &str = "out";
pub const SPEAKERS: &str = "speakers";
pub const EDGES: [&str; 5] = [MICROPHONE, PEOPLE, STREAMS, ROOM, SPEAKERS];
/// More are not sent: the server limits the tracks of a person.
pub const MAX_EXITS: usize = 8;

/// Where sound comes from. Every track runs on its own the nodes that it reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Track {
    /// With the nodes that bring sound of their own.
    Microphone,
    /// One for each of the others.
    People,
    /// One for everything else that they send.
    Streams,
}

impl Track {
    pub const ALL: [Self; 3] = [Self::Microphone, Self::People, Self::Streams];

    pub fn source(self) -> &'static str {
        match self {
            Self::Microphone => MICROPHONE,
            Self::People => PEOPLE,
            Self::Streams => STREAMS,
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

    /// Of one of the switches of an exit.
    pub fn is_set(&self, switch: &Param) -> bool {
        switch.repair(self.values.get(switch.id).copied()) != 0.0
    }

    /// Of an exit, in bits per second. Transparent for speech in mono, or else for nearly
    /// everything in stereo.
    pub fn bitrate(&self) -> u32 {
        if self.is_set(&ONLY_SPEECH) { 48_000 } else { 128_000 }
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
        for (kind, from, to) in [(RNNOISE, MICROPHONE, ROOM), (CLARITY, PEOPLE, SPEAKERS)] {
            let node = new.add(kind);
            new.put_into(&node, &Wire::between(from, to));
        }
        new
    }
}

impl Graph {
    /// Everything goes straight through.
    pub fn plain() -> Self {
        let wires = [(MICROPHONE, ROOM), (PEOPLE, SPEAKERS)];
        let mut new = Self { wires: wires.map(|(from, to)| Wire::between(from, to)).into(), nodes: vec![] };
        new.complete();
        new
    }

    /// The nodes of this kind that are in the graph.
    pub fn all(&self, kind: &str) -> impl Iterator<Item = &Slot> {
        self.nodes.iter().filter(move |s| s.on && s.kind() == kind)
    }

    /// Those that are sent.
    pub fn exits(&self) -> impl Iterator<Item = &Slot> {
        self.all(ROOM).take(MAX_EXITS)
    }

    /// What the others call the sound of this exit: after what brings it, or nothing if the
    /// microphone gets there. Then it is the user's voice.
    pub fn note(&self, exit: &str) -> String {
        let brings = |s: &&Slot| s.extension().is_some_and(|e| e.inputs.is_empty()) && self.reaches(&s.id, exit);
        if self.all(MICROPHONE).any(|s| self.reaches(&s.id, exit)) {
            return String::new();
        }
        let names: Vec<_> = self.nodes.iter().filter(brings).filter_map(|s| Some(s.extension()?.name)).collect();
        names.join(", ")
    }

    /// The user's voice goes to the speakers instead, for a user who listens to themself;
    /// or to where the voices of the others go.
    pub(crate) fn checked(&self, as_other: bool) -> Self {
        let mut new = self.clone();
        let from = |kind| self.wires.iter().filter(move |w| self.all(kind).any(|s| s.id == w.from.node));
        let to: Vec<_> = match as_other {
            true => from(PEOPLE).map(|w| w.to.clone()).collect(),
            false => self.all(SPEAKERS).map(|s| Port::new(&s.id, 0)).collect(),
        };
        let voice = |w: &&Wire| self.all(ROOM).any(|s| s.id == w.to.node && self.note(&s.id).is_empty());
        for sent in self.wires.iter().filter(voice) {
            to.iter().for_each(|to| _ = new.connect(Wire::new(sent.from.clone(), to.clone())));
        }
        new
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
        slots.collect()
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
        })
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

    /// Wires up what a plugin brings, unless the user has had it before: see [`Kind::inputs`].
    pub fn introduce(&mut self, kind: &Kind) {
        if !kind.inputs.is_empty() || EDGES.contains(&kind.id) || self.nodes.iter().any(|s| s.kind() == kind.id) {
            return;
        }
        let (node, exit) = (self.add(kind.id), self.add(ROOM));
        let mut ends = vec![exit.clone()];
        if let Some(slot) = self.slot_mut(&exit) {
            let values = [(ONLY_SPEECH, false), (ON_REQUEST, kind.recorded)];
            slot.values = values.map(|(switch, on)| (switch.id.to_owned(), f32::from(on))).into();
        }
        if !kind.recorded {
            ends.extend(self.all(SPEAKERS).next().map(|s| s.id.clone()));
        }
        // Mono goes to the first input, and the sides to those after it.
        let first = u32::from(kind.outputs.len() > 1);
        for (end, output) in ends.iter().flat_map(|end| (0..kind.outputs.len() as u32).map(move |o| (end, o))) {
            self.wires.push(Wire::new(Port::new(&node, output), Port::new(end, first + output)));
        }
    }

    /// Moves a node into a wire, see [`sleep_graph::Graph::put_into`].
    pub fn put_into(&mut self, node: &str, wire: &Wire) {
        self.change(|g| g.put_into(node, wire));
    }

    /// Drops what cannot be, and adds the edges that older settings have no nodes for.
    pub fn complete(&mut self) {
        for edge in EDGES {
            if self.slot(edge).is_none() && self.wires.iter().any(|w| w.touches(edge)) {
                self.add(edge);
            }
        }
        if self.slot(STREAMS).is_none() && self.slot(SPEAKERS).is_some() {
            self.add(STREAMS);
            let wire = |side| Wire::new(Port::new(STREAMS, side), Port::new(SPEAKERS, side + 1));
            self.wires.extend([0, 1].map(wire));
        }
        let mut seen = std::collections::HashSet::new();
        self.nodes.retain(|s| seen.insert(s.id.clone()));
        let off: Vec<_> = self.nodes.iter().filter(|s| !s.on).map(|s| s.id.clone()).collect();
        self.change(|g| off.iter().for_each(|node| g.take_out(node)));
        self.check_wires();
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
