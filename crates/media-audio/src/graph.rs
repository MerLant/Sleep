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

    /// These nodes one after the other on the way of a track, for tests. Those without an
    /// input stand beside it.
    #[cfg(test)]
    pub fn chain(track: Track, nodes: impl IntoIterator<Item = Slot>) -> Self {
        let end = if track == Track::Microphone { VOICE } else { SPEAKERS };
        let mut new = Self::plain();
        for slot in nodes {
            let id = slot.id.clone();
            let brings = slot.extension().is_some_and(|e| e.inputs.is_empty());
            new.nodes.push(slot);
            if brings {
                new.wires.push(Wire::between(&id, SOUNDS));
                continue;
            }
            let ways = |w: &&Wire| w.to == Port::new(end, 0) && new.after([track.source()]).contains(&&*w.from.node);
            let last = new.wires.iter().find(ways).unwrap().clone();
            new.put_into(&id, &last);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{BEEPER, LISTENER, MIXER, install, slot};

    const MIC: Track = Track::Microphone;

    /// Without those that go straight through.
    fn wires(graph: &Graph) -> Vec<String> {
        let straight = Graph::plain().wires;
        let mut wires: Vec<_> = graph.wires.iter().filter(|w| !straight.contains(w)).map(Wire::to_string).collect();
        wires.sort();
        wires
    }

    fn wire(text: &str) -> Wire {
        Wire::try_from(text.to_owned()).unwrap()
    }

    #[test]
    fn only_nodes_that_bring_sound_come_by_themselves() {
        install();
        let mut g = Graph::plain();
        g.complete();
        assert_eq!(wires(&g), ["beeper:0 > sounds:0", "beeper:0 > speakers:0"]);
        assert_eq!(g.nodes.len(), 1);
        // Again changes nothing, nor does it bring back what the user has taken away.
        g.disconnect(&wire("beeper:0 > speakers:0"));
        let before = g.clone();
        g.complete();
        assert_eq!(g, before);
        g.remove(BEEPER);
        g.complete();
        assert!(wires(&g).is_empty());
    }

    #[test]
    fn nodes_are_moved_between_wires() {
        install();
        let mut g = Graph::chain(MIC, [slot("rn_noise"), slot("clarity"), slot(LISTENER), slot(BEEPER)]);
        g.put_into("clarity", &wire("in:0 > rn_noise:0"));
        assert!(wires(&g).contains(&"in:0 > clarity:0".into()) && wires(&g).contains(&"clarity:0 > rn_noise:0".into()));
        assert!(wires(&g).contains(&"rn_noise:0 > out:0".into()));
        // It hears what it is put to, and does not cut the wire.
        g.put_into(LISTENER, &wire("clarity:0 > rn_noise:0"));
        g.put_into(BEEPER, &wire("in:0 > clarity:0"));
        assert_eq!(
            wires(&g),
            [
                "beeper:0 > clarity:0",
                "clarity:0 > listener:0",
                "clarity:0 > rn_noise:0",
                "in:0 > clarity:0",
                "rn_noise:0 > out:0"
            ]
        );
        // Into its own wire, or one that is gone: nothing happens.
        let before = g.clone();
        g.put_into("clarity", &wire("in:0 > clarity:0"));
        g.put_into("clarity", &wire("in:0 > out:0"));
        assert_eq!(g, before);
        g.remove("clarity");
        assert_eq!(wires(&g).first().unwrap(), "beeper:0 > listener:0");
        assert!(wires(&g).contains(&"in:0 > rn_noise:0".into()));
    }

    #[test]
    fn a_kind_may_be_added_twice_and_remembers_its_parameters() {
        install();
        let mut g = Graph::plain();
        assert_eq!([g.add("clarity"), g.add("clarity")], ["clarity", "clarity-2"]);
        g.put_into("clarity", &wire("in:0 > out:0"));
        g.put_into("clarity-2", &wire("people:0 > speakers:0"));
        assert_eq!(
            wires(&g),
            ["clarity-2:0 > speakers:0", "clarity:0 > out:0", "in:0 > clarity:0", "people:0 > clarity-2:0"]
        );
        assert_eq!(g.slot("clarity-2").unwrap().kind(), "clarity");
        g.slot_mut("clarity-2").unwrap().values.insert("strength".into(), 70.0);
        g.remove("clarity");
        g.remove("clarity-2");
        assert!(wires(&g).is_empty() && g.nodes.len() == 1);
        let id = g.add("clarity");
        assert!(g.slot(&id).is_some_and(|s| s.on && s.values["strength"] == 70.0));
        // One that was off in the middle of a row leaves it.
        g.put_into(&id, &wire("in:0 > out:0"));
        g.slot_mut(&id).unwrap().on = false;
        g.complete();
        assert!(!g.wires.iter().any(|w| w.touches(&id)) && g.reaches(MICROPHONE, VOICE));
    }

    #[test]
    fn impossible_wires_are_refused() {
        install();
        let mut g = Graph::chain(MIC, [slot("rn_noise"), slot("clarity"), slot(MIXER)]);
        g.add("unavailable");
        assert!(g.connect(wire("in:0 > unavailable:8")).is_err());
        assert!(g.connect(wire("in:0 > unavailable:7")).is_ok());
        for circle in ["clarity:0 > rn_noise:0", "rn_noise:0 > rn_noise:0"] {
            assert!(g.connect(wire(circle)).unwrap_err().contains("по кругу"));
        }
        for wrong in ["in:1 > out:0", "in:0 > out:1", "in:0 > mixer:2", "in:0 > nothing:0", "sounds:0 > out:0"] {
            assert!(g.connect(wire(wrong)).is_err(), "{wrong}");
        }
        assert!(g.connect(wire("in:0 > mixer:1")).is_ok());
        // By hand, in the settings.
        g.wires.push(wire("mixer:0 > rn_noise:0"));
        g.wires.push(wire("in:0 > mixer:1"));
        g.complete();
        assert!(!g.reaches(MIXER, "rn_noise") && g.reaches(MIXER, VOICE));
    }

    #[test]
    fn a_listener_may_hear_everybody_but_nobody_is_sent_back() {
        install();
        let mut g = Graph::chain(MIC, [slot("clarity"), slot(LISTENER)]);
        for all in ["people:0 > listener:0", "people_sounds:0 > listener:0"] {
            assert_eq!(g.connect(wire(all)), Ok(()));
        }
        let before = g.clone();
        for back in ["people:0 > out:0", "people_sounds:0 > sounds:0", "people:0 > clarity:0"] {
            assert!(g.connect(wire(back)).unwrap_err().contains("обратно"), "{back}");
        }
        assert_eq!(g, before);
    }
}
