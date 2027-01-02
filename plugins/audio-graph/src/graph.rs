//! Audio routing graph: nodes, wires, presets, and exit metadata.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sleep_audio_common::{Exit, ExitInfo, Kind, MAX_PORTS, Role, Route, Track};
use sleep_graph::Refusal;
pub use sleep_graph::{Port, Wire};

use crate::extension::{Extension, Registry, Values};

pub const MAX_EXITS: usize = 8;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Slot {
    pub id: String,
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

    pub fn extension(&self, reg: &Registry) -> Option<Arc<Extension>> {
        reg.find(self.kind())
    }

    pub fn role(&self, reg: &Registry) -> Role {
        self.extension(reg).map_or(Role::Plain, |e| e.role)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Graph {
    pub wires: Vec<Wire>,
    pub nodes: Vec<Slot>,
}

impl Graph {
    pub fn exits<'a>(&'a self, reg: &'a Registry) -> impl Iterator<Item = (&'a Slot, &'static Exit)> + 'a {
        self.nodes
            .iter()
            .filter(|s| s.on)
            .filter_map(move |s| match s.role(reg) {
                Role::Exit(out) => Some((s, out)),
                _ => None,
            })
            .take(MAX_EXITS)
    }

    fn inputs<'a>(&'a self, reg: &'a Registry, track: Track) -> impl Iterator<Item = &'a Slot> + 'a {
        self.nodes.iter().filter(move |s| s.on && matches!(s.role(reg), Role::Input(t, _) if track == t))
    }

    pub fn sources<'a>(&'a self, reg: &'a Registry, exit: &'a str) -> impl Iterator<Item = Arc<Extension>> + 'a {
        self.nodes.iter().filter_map(move |s| {
            let e = s.extension(reg)?;
            (s.on && e.inputs.is_empty() && self.reaches(&s.id, exit)).then_some(e)
        })
    }

    pub fn note(&self, reg: &Registry, exit: &str, catalog: &sleep_plugin::i18n::Catalog) -> String {
        if self.inputs(reg, Track::Microphone).any(|s| self.reaches(&s.id, exit)) {
            return String::new();
        }
        self.sources(reg, exit).map(|e| catalog.t(e.name)).collect::<Vec<_>>().join(", ")
    }

    pub fn exit_infos(&self, reg: &Registry, catalog: &sleep_plugin::i18n::Catalog) -> Vec<ExitInfo> {
        self.exits(reg)
            .map(|(slot, out)| {
                let on_request = out.on_request.is_some_and(|p| p.repair(slot.values.get(p.id).copied()) != 0.0);
                let mut sources = self.sources(reg, &slot.id).filter(|e| matches!(e.role, Role::Source(_)));
                let group = sources
                    .next()
                    .filter(|_| on_request && sources.next().is_none())
                    .map(|e| e.id.to_owned());
                ExitInfo { id: slot.id.clone(), note: self.note(reg, &slot.id, catalog), group, on_request }
            })
            .collect()
    }

    pub fn slot(&self, id: &str) -> Option<&Slot> {
        self.nodes.iter().find(|s| s.id == id)
    }

    pub fn slot_mut(&mut self, id: &str) -> Option<&mut Slot> {
        self.nodes.iter_mut().find(|s| s.id == id)
    }

    fn edit<'a>(&'a mut self, reg: &'a Registry) -> sleep_graph::Graph<'a, impl Fn(&str) -> Option<(usize, usize)> + 'a> {
        let nodes = &self.nodes;
        let ports = move |id: &str| {
            let slot = nodes.iter().find(|s| s.id == id)?;
            Some(slot.extension(reg).map_or((MAX_PORTS, MAX_PORTS), |e| (e.inputs.len(), e.outputs.len())))
        };
        sleep_graph::Graph { ports, wires: &mut self.wires }
    }

    pub fn after<'a>(&'a self, from: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        sleep_graph::after(&self.wires, from)
    }

    pub fn reaches(&self, from: &str, to: &str) -> bool {
        self.after([from]).contains(&to)
    }

    pub fn connect(&mut self, reg: &Registry, wire: Wire, catalog: &sleep_plugin::i18n::Catalog) -> Result<(), String> {
        self.edit(reg).connect(wire).map_err(|refusal| match refusal {
            Refusal::NoSuchPort => catalog.t("graph.no_such_port").to_owned(),
            Refusal::Circle => catalog.t("graph.circle").to_owned(),
        })
    }

    pub fn disconnect(&mut self, wire: &Wire) {
        self.wires.retain(|w| w != wire);
    }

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

    pub fn install(&mut self, reg: &Registry, kinds: &[&Kind]) {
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
        self.complete(reg);
    }

    pub fn put_into(&mut self, reg: &Registry, node: &str, wire: &Wire) {
        self.edit(reg).put_into(node, wire);
    }

    pub fn complete(&mut self, reg: &Registry) {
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
        let mut graph = self.edit(reg);
        off.iter().for_each(|node| graph.take_out(node));
        graph.check_wires();
    }

    pub fn check_wires(&mut self, reg: &Registry) {
        self.edit(reg).check_wires();
    }

    pub fn remove(&mut self, reg: &Registry, node: &str) {
        self.edit(reg).take_out(node);
        let Some(kind) = self.slot(node).map(|s| s.kind().to_owned()) else { return };
        let known = reg.find(&kind).is_some();
        self.nodes.retain(|s| if s.id == node { known } else { s.on || s.kind() != kind });
        if let Some(slot) = self.slot_mut(node) {
            slot.on = false;
        }
    }
}
