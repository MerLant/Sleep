//! What the nodes of a [graph](sleep_graph) are when it carries sound. The
//! microphone, the speakers and both ends of the room come from plugins. They are nodes like any
//! other, and there may be several of a kind.
//!
//! Voices are not mixed on the way: what comes from different [`Track`]s, and from
//! different people, goes through copies of the nodes of its own.

use serde::{Deserialize, Serialize};

use sleep_graph::Refusal;
pub use sleep_graph::{Port, Wire};
pub use sleep_plugin::sound::Track;
use sleep_plugin::sound::{Exit, Kind, MAX_PORTS, Role, Route, Tap};

use crate::extension::{Extension, Values};

/// More are not sent: the server limits the tracks of a person.
pub const MAX_EXITS: usize = 8;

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

    pub fn role(&self) -> Role {
        self.extension().map_or(Role::Plain, |e| e.role)
    }

    pub fn extension(&self) -> Option<&'static Extension> {
        Extension::find(self.kind())
    }
}

/// Nodes whose plugin is not loaded stay in here, and let everything through.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Graph {
    pub wires: Vec<Wire>,
    pub nodes: Vec<Slot>,
}

impl Graph {
    pub fn exits(&self) -> impl Iterator<Item = (&Slot, &'static Exit)> {
        let exit = |s: &Slot| if let Role::Exit(out) = s.role() { Some(out) } else { None };
        self.nodes.iter().filter(|s| s.on).filter_map(move |s| Some((s, exit(s)?))).take(MAX_EXITS)
    }

    fn inputs(&self, track: Track) -> impl Iterator<Item = &Slot> {
        self.nodes.iter().filter(move |s| s.on && matches!(s.role(), Role::Input(t, _) if track == t))
    }

    pub fn sources<'a>(&'a self, exit: &'a str) -> impl Iterator<Item = &'static Extension> + 'a {
        self.nodes.iter().filter_map(move |s| {
            let e = s.extension()?;
            (s.on && e.inputs.is_empty() && self.reaches(&s.id, exit)).then_some(e)
        })
    }

    pub fn note(&self, exit: &str) -> String {
        if self.inputs(Track::Microphone).any(|s| self.reaches(&s.id, exit)) {
            return String::new();
        }
        self.sources(exit).map(|e| e.name).collect::<Vec<_>>().join(", ")
    }

    pub(crate) fn checked(&self, as_other: bool) -> Self {
        let mut new = self.clone();
        for (exit, output) in self.exits().filter(|(s, _)| self.note(&s.id).is_empty()) {
            let Some(taps) = output.monitor else { continue };
            let playback = |s: &&Slot| s.on && matches!(s.role(), Role::Playback);
            let to: Vec<_> = match taps[usize::from(as_other)] {
                Tap::Playback(i) => self.nodes.iter().filter(playback).map(|s| Port::new(&s.id, i)).collect(),
                Tap::After(t) => {
                    let from = |w: &&Wire| self.inputs(t).any(|s| s.id == w.from.node);
                    self.wires.iter().filter(from).map(|w| w.to.clone()).collect()
                }
            };
            for sent in self.wires.iter().filter(|w| w.to.node == exit.id) {
                to.iter().for_each(|to| _ = new.connect(Wire::new(sent.from.clone(), to.clone())));
            }
        }
        // A partially encoded block must not leave the monitor after the check.
        new.nodes.retain(|s| !matches!(s.role(), Role::Exit(_)));
        new
    }

    pub fn slot(&self, id: &str) -> Option<&Slot> {
        self.nodes.iter().find(|s| s.id == id)
    }

    pub fn slot_mut(&mut self, id: &str) -> Option<&mut Slot> {
        self.nodes.iter_mut().find(|s| s.id == id)
    }

    fn edit(&mut self) -> sleep_graph::Graph<'_, impl Fn(&str) -> Option<(usize, usize)>> {
        let nodes = &self.nodes;
        let ports = |id: &str| {
            let slot = nodes.iter().find(|s| s.id == id)?;
            Some(slot.extension().map_or((MAX_PORTS, MAX_PORTS), |e| (e.inputs.len(), e.outputs.len())))
        };
        sleep_graph::Graph { ports, wires: &mut self.wires }
    }

    /// These nodes, and all that something of theirs gets to.
    pub fn after<'a>(&'a self, from: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        sleep_graph::after(&self.wires, from)
    }

    pub fn reaches(&self, from: &str, to: &str) -> bool {
        self.after([from]).contains(&to)
    }

    pub fn connect(&mut self, wire: Wire) -> Result<(), &'static str> {
        self.edit().connect(wire).map_err(|refusal| match refusal {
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
        self.fresh(kind)
    }

    fn fresh(&mut self, kind: &str) -> String {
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

    /// Apply presets once, after their destinations are available, in either load order.
    pub fn install(&mut self, kinds: &[&Kind]) {
        let send = kinds.iter().find(|k| matches!(k.role, Role::Exit(_)));
        let play = kinds.iter().find(|k| matches!(k.role, Role::Playback));
        let target = |r: &Route| if matches!(r, Route::Play(_)) { play } else { send };
        for kind in [send, play].into_iter().flatten().chain(kinds) {
            if self.nodes.iter().any(|s| s.kind() == kind.id) {
                continue;
            }
            let routes = match &kind.role {
                Role::Plain => continue,
                Role::Input(_, route) => std::slice::from_ref(route),
                Role::Source(routes) => *routes,
                _ => &[],
            };
            let Some(ends) = routes.iter().map(target).collect::<Option<Vec<_>>>() else { continue };
            let node = self.add(kind.id);
            for (&route, end) in routes.iter().zip(ends) {
                let (id, first) = match (route, end.role) {
                    (Route::Separate(i, request), Role::Exit(out)) => {
                        let id = self.fresh(end.id);
                        let values = &mut self.slot_mut(&id).unwrap().values;
                        values.extend(out.media.iter().map(|&(k, v)| (k.to_owned(), v)));
                        if let Some(key) = out.on_request {
                            values.insert(key.id.into(), f32::from(request));
                        }
                        (id, i)
                    }
                    (Route::Play(i) | Route::Send(i), _) => (end.id.to_owned(), i),
                    _ => continue,
                };
                for i in 0..kind.outputs.len() as u32 {
                    self.wires.push(Wire::new(Port::new(&node, i), Port::new(&id, first.saturating_add(i))));
                }
            }
        }
        self.complete();
    }

    /// Moves a node into a wire, see [`sleep_graph::Graph::put_into`].
    pub fn put_into(&mut self, node: &str, wire: &Wire) {
        self.edit().put_into(node, wire);
    }

    /// Older settings named endpoints only in wires.
    pub fn complete(&mut self) {
        for wire in self.wires.clone() {
            for id in [wire.from.node, wire.to.node] {
                if self.slot(&id).is_none() {
                    self.add(&id);
                }
            }
        }
        let mut seen = std::collections::HashSet::new();
        self.nodes.retain(|s| seen.insert(s.id.clone()));
        let off: Vec<_> = self.nodes.iter().filter(|s| !s.on).map(|s| s.id.clone()).collect();
        let mut graph = self.edit();
        off.iter().for_each(|node| graph.take_out(node));
        graph.check_wires();
    }

    /// Settings may have been edited by hand, and a plugin may have fewer ports now.
    pub(crate) fn check_wires(&mut self) {
        self.edit().check_wires();
    }

    /// Takes a node out of the graph. Its parameters are kept, for one of each kind.
    pub fn remove(&mut self, node: &str) {
        self.edit().take_out(node);
        let Some(kind) = self.slot(node).map(|s| s.kind().to_owned()) else { return };
        let known = Extension::find(&kind).is_some();
        self.nodes.retain(|s| if s.id == node { known } else { s.on || s.kind() != kind });
        if let Some(slot) = self.slot_mut(node) {
            slot.on = false;
        }
    }
}
