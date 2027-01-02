//! Audio routing graph, DSP engine, and sound settings page — all as a plugin.

pub mod engine;
pub mod extension;
pub mod graph;
pub mod pipeline;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use sleep_audio_common::{
    AudioUi, ExitInfo, GraphBackend, GraphService, NodeOffer, NodeState, Port, Role, SCHEMA, Source, TOPIC_GRAPH,
    TOPIC_NODES, Track, Wire, Work, prefix_ids,
};
use sleep_plugin::events::Events;
use sleep_plugin::ext::{Provided, Watching};
use sleep_plugin::i18n::Catalog;
use sleep_plugin::ui::{
    self, Color, GraphCard, GraphChange, GraphKind, GraphPort, GraphWire, Input, Look, Part, Region, View, button,
    column, note, param_with, section, text,
};
use sleep_plugin::{Client, Plugin};

use crate::engine::{AudioEngine, EngineEvent};
use crate::extension::Registry;
use crate::graph::{Graph, Port as GPort, Slot, Wire as GWire};
use crate::pipeline::Health;

const PAGE_ID: &str = "sound";

sleep_plugin::export!(open);

pub fn open(client: Client) -> Result<Box<dyn Plugin>, String> {
    Ok(Box::new(AudioGraph::new(client)))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Inner {
    graph: Graph,
    engine: Option<AudioEngine>,
    health: BTreeMap<Arc<str>, Health>,
    voices: HashMap<u64, (Source, Track)>,
    watchers: Vec<Events<Work>>,
    uis: BTreeMap<String, AudioUi>,
    catalog: Catalog,
    active: bool,
}

struct Shared {
    client: Client,
    path: PathBuf,
    registry: Registry,
    graph_open: AtomicBool,
    next_voice: AtomicU64,
    inner: Mutex<Inner>,
}

impl Shared {
    fn save(&self, graph: &Graph) {
        if let Some(dir) = self.path.parent().filter(|p| !p.as_os_str().is_empty())
            && std::fs::create_dir_all(dir).is_ok()
            && let Ok(text) = toml::to_string_pretty(graph)
        {
            let _ = std::fs::write(&self.path, text);
        }
    }
}

fn sync_engine(shared: &Arc<Shared>, inner: &mut Inner) {
    inner.watchers.retain(Events::is_heard);
    if !inner.active {
        inner.engine = None;
        inner.health.clear();
        return;
    }
    if let Some(engine) = &inner.engine {
        engine.apply(inner.graph.clone());
        return;
    }
    let weak = Arc::downgrade(shared);
    let client = shared.client.clone();
    match AudioEngine::start(inner.graph.clone(), shared.registry.clone(), move |event| match event {
        EngineEvent::NodeError(e) => {
            let msg = client.state().tf("error.node_disabled", &[("error", &e)]);
            client.ui().notify(msg);
        }
        EngineEvent::Nodes(nodes) => {
            if let Some(s) = weak.upgrade() {
                lock(&s.inner).health = nodes;
                s.client.ui().redraw();
            }
        }
    }) {
        Ok(engine) => {
            for (&id, &(source, track)) in &inner.voices {
                engine.add_voice(id, source, track);
            }
            for w in &inner.watchers {
                engine.watch(w.clone());
            }
            inner.engine = Some(engine);
        }
        Err(e) => {
            let msg = shared.client.state().tf("error.audio_error", &[("error", &e)]);
            shared.client.ui().notify(msg);
        }
    }
}

impl GraphBackend for Shared {
    fn node(&self, kind: &str) -> Option<NodeState> {
        let inner = lock(&self.inner);
        let ext = self.registry.find(kind)?;
        let mut matches = inner.graph.nodes.iter().filter(|s| s.kind() == kind);
        let slot = matches.clone().find(|s| s.on).or_else(|| matches.next())?;
        let ids = ext.params.iter().map(|p| p.id.to_owned());
        let values = ids.zip(ext.values(&slot.values)).collect();
        let ends = inner.graph.after([&*slot.id]).into_iter().filter_map(|id| inner.graph.slot(id)?.extension(&self.registry));
        let on = slot.on && ends.clone().any(|e| e.outputs.is_empty());
        Some(NodeState { id: slot.kind().to_owned(), on, values })
    }

    fn configure(&self, kind: &str, param: &str, value: f32) {
        let mut inner = lock(&self.inner);
        let Some(ext) = self.registry.find(kind) else { return };
        let Some(p) = ext.params.iter().find(|p| p.id == param) else { return };
        let repaired = p.repair(Some(value));
        let mut changed = false;
        for slot in &mut inner.graph.nodes {
            if slot.kind() == kind {
                slot.values.insert(p.id.into(), repaired);
                changed = true;
            }
        }
        if changed {
            self.save(&inner.graph);
            if let Some(engine) = &inner.engine {
                engine.apply(inner.graph.clone());
            }
            self.client.ui().redraw();
        }
    }

    fn graph_open(&self) -> bool {
        self.graph_open.load(Ordering::Relaxed)
    }

    fn wires(&self) -> Vec<Wire> {
        let inner = lock(&self.inner);
        inner
            .graph
            .wires
            .iter()
            .map(|w| Wire {
                from: Port { node: w.from.node.clone(), number: w.from.number },
                to: Port { node: w.to.node.clone(), number: w.to.number },
            })
            .collect()
    }

    fn exits(&self) -> Vec<ExitInfo> {
        let inner = lock(&self.inner);
        inner.graph.exit_infos(&self.registry, &inner.catalog)
    }

    fn watch(&self, listener: Events<Work>) {
        let mut inner = lock(&self.inner);
        inner.watchers.retain(Events::is_heard);
        if let Some(engine) = &inner.engine {
            engine.watch(listener.clone());
        }
        inner.watchers.push(listener);
    }

    fn add_voice(&self, source: Source, track: Track) -> u64 {
        let id = self.next_voice.fetch_add(1, Ordering::Relaxed);
        let mut inner = lock(&self.inner);
        inner.voices.insert(id, (source, track));
        if let Some(engine) = &inner.engine {
            engine.add_voice(id, source, track);
        }
        id
    }

    fn remove_voice(&self, id: u64) {
        let mut inner = lock(&self.inner);
        inner.voices.remove(&id);
        if let Some(engine) = &inner.engine {
            engine.remove_voice(id);
        }
    }

    fn set_ui(&self, owner: &str, ui: AudioUi) {
        lock(&self.inner).uis.insert(owner.to_owned(), ui);
        self.client.ui().redraw();
    }

    fn clear_ui(&self, owner: &str) {
        if lock(&self.inner).uis.remove(owner).is_some() {
            self.client.ui().redraw();
        }
    }
}

fn load_graph(path: &Path) -> Graph {
    std::fs::read_to_string(path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default()
}

pub struct AudioGraph {
    client: Client,
    shared: Arc<Shared>,
    selected: Option<String>,
    _service: Provided,
    _watch_nodes: Watching,
}

impl AudioGraph {
    pub fn new(client: Client) -> Self {
        let path = client.data().join("graph.toml");
        let graph = load_graph(&path);
        let registry = Registry::default();
        let shared = Arc::new(Shared {
            client: client.clone(),
            path,
            registry: registry.clone(),
            graph_open: AtomicBool::new(false),
            next_voice: AtomicU64::new(1),
            inner: Mutex::new(Inner {
                graph,
                engine: None,
                health: BTreeMap::new(),
                voices: HashMap::new(),
                watchers: vec![],
                uis: BTreeMap::new(),
                catalog: Catalog::default(),
                active: false,
            }),
        });
        let service = client.ext().provide(TOPIC_GRAPH, SCHEMA, GraphService(shared.clone()));
        let s = shared.clone();
        let watch_nodes = client.ext().watch(TOPIC_NODES, SCHEMA, move |entries| {
            let offers: Vec<_> = entries
                .iter()
                .map(|e| (e.plugin.clone(), unsafe { e.data.downcast_ref::<NodeOffer>() }))
                .collect();
            s.registry.replace(offers);
            let all = s.registry.all();
            let kinds: Vec<&sleep_audio_common::Kind> = all.iter().map(|e| &***e).collect();
            let mut inner = lock(&s.inner);
            inner.graph.install(&s.registry, &kinds);
            s.save(&inner.graph);
            sync_engine(&s, &mut inner);
            s.client.ui().redraw();
        });
        Self { client, shared, selected: None, _service: service, _watch_nodes: watch_nodes }
    }

    fn mutate(&self, f: impl FnOnce(&mut Graph, &Registry, &Catalog)) {
        let mut inner = lock(&self.shared.inner);
        let catalog = inner.catalog.clone();
        f(&mut inner.graph, &self.shared.registry, &catalog);
        self.shared.save(&inner.graph);
        sync_engine(&self.shared, &mut inner);
    }

    fn page_view(&self, catalog: &Catalog) -> View {
        let inner = lock(&self.shared.inner);
        let reg = &self.shared.registry;
        let graph = &inner.graph;

        let mut before = vec![];
        let mut after = vec![];
        for (owner, ui) in &inner.uis {
            let prefix = format!("ext:{owner}:");
            for v in &ui.before_graph {
                let mut v = v.clone();
                prefix_ids(&mut v, &prefix);
                before.push(v);
            }
            for v in &ui.after_graph {
                let mut v = v.clone();
                prefix_ids(&mut v, &prefix);
                after.push(v);
            }
        }

        let cards: Vec<_> = graph
            .nodes
            .iter()
            .filter(|s| s.on)
            .map(|slot| self.card(slot, graph, &inner, reg, catalog))
            .collect();

        let wires: Vec<_> = graph
            .wires
            .iter()
            .map(|w| GraphWire {
                from: GraphPort { node: w.from.node.clone(), number: w.from.number },
                to: GraphPort { node: w.to.node.clone(), number: w.to.number },
            })
            .collect();

        let kinds: Vec<_> = reg
            .all()
            .into_iter()
            .map(|e| GraphKind {
                id: e.id.into(),
                name: catalog.t(e.name).into(),
                about: catalog.t(e.about).into(),
            })
            .collect();

        let editor = ui::graph("graph", ui::Graph { cards, wires, kinds });

        let selected = self.selected.as_deref().and_then(|id| {
            let slot = graph.slot(id).filter(|s| s.on)?;
            let ext = reg.find(slot.kind())?;
            let params: Vec<_> = ext
                .params
                .iter()
                .zip(ext.values(&slot.values))
                .map(|(p, v)| {
                    let mut view = param_with(p, v, catalog);
                    prefix_ids(&mut view, &format!("param:{}:", slot.id));
                    view
                })
                .collect();
            let body: Vec<View> = if params.is_empty() {
                vec![note(catalog.t("audio.node_no_params"))]
            } else {
                params
            };
            let header = column([text(catalog.t(ext.name)).bold(), note(catalog.t(ext.about))]).gap(2.0);
            Some(
                column(std::iter::once(header).chain(body))
                    .paddings(12.0, 8.0)
                    .radius(6.0)
                    .background(Color::Raised),
            )
        });

        let mut items = vec![];
        items.extend(before);
        items.push(editor);
        items.extend(after);
        items.extend(selected);
        items.push(note(catalog.t("audio.routing_hint")));

        column([section(catalog.t("audio.routing"), items)])
            .padding(20.0)
            .grow()
            .scroll()
    }

    fn card(&self, slot: &Slot, graph: &Graph, inner: &Inner, reg: &Registry, catalog: &Catalog) -> GraphCard {
        let ext = reg.find(slot.kind());
        let (in_count, out_count) = match &ext {
            Some(e) => (e.inputs.len() as u32, e.outputs.len() as u32),
            None => {
                let used = |port: fn(&GWire) -> &GPort| {
                    graph.wires.iter().map(port).filter(|p| p.node == slot.id).map(|p| p.number + 1).max().unwrap_or(1)
                };
                (used(|w| &w.to), used(|w| &w.from))
            }
        };
        let port_names = |known: &[&'static str], count: u32| -> Vec<String> {
            (0..count as usize).map(|n| known.get(n).map_or("?", |k| catalog.t(k)).to_owned()).collect()
        };
        let number = slot.id.strip_prefix(slot.kind()).unwrap_or_default().replace('-', " ");
        let title = format!("{}{number}", ext.as_ref().map_or(slot.kind(), |e| catalog.t(e.name)));

        let body = if ext.is_none() {
            vec![note(catalog.t("audio.node_disabled"))]
        } else if !graph.wires.iter().any(|w| w.touches(&slot.id)) {
            vec![text(catalog.t("audio.node_unconnected")).text_size(12.0).color(Color::Moon)]
        } else {
            match inner.health.get(slot.id.as_str()) {
                Some(Health::Loading) => vec![note(catalog.t("audio.node_loading"))],
                Some(Health::Failed) => vec![
                    text(catalog.t("audio.node_failed"))
                        .text_size(12.0)
                        .color(Color::Danger),
                ],
                _ => {
                    let mut views = vec![];
                    for (owner, ui) in &inner.uis {
                        if let Some(card_views) = ui.cards.get(&slot.id) {
                            let prefix = format!("ext:{owner}:");
                            for v in card_views {
                                let mut v = v.clone();
                                prefix_ids(&mut v, &prefix);
                                views.push(v);
                            }
                        }
                    }
                    views
                }
            }
        };

        GraphCard {
            id: slot.id.clone(),
            title,
            inputs: port_names(ext.as_ref().map_or(&[], |e| e.inputs), in_count),
            outputs: port_names(ext.as_ref().map_or(&[], |e| e.outputs), out_count),
            pinned: matches!(slot.role(reg), Role::Input(..) | Role::Playback | Role::Exit(_)).then_some(0),
            faded: ext.is_none(),
            selected: self.selected.as_deref() == Some(slot.id.as_str()),
            body,
        }
    }
}

impl Plugin for AudioGraph {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        let open = state.page.as_deref() == Some(PAGE_ID);
        self.shared.graph_open.store(open, Ordering::Relaxed);
        {
            let mut inner = lock(&self.shared.inner);
            inner.catalog = state.catalog.clone();
            let active = state.room.is_some() || open;
            if inner.active != active {
                inner.active = active;
                sync_engine(&self.shared, &mut inner);
            }
        }
        let label = state.t("settings.tab_audio");
        let open_btn = button("open-sound", label).with_icon("volume-2").small().look(Look::Outline).chosen(open);
        vec![
            Part::after(Region::TopBar, open_btn),
            Part::page(PAGE_ID, label, self.page_view(&state.catalog)),
        ]
    }

    fn input(&mut self, id: &str, input: Input) {
        if id == "open-sound" && input == Input::Click {
            if self.client.state().page.as_deref() == Some(PAGE_ID) {
                self.client.ui().close();
            } else {
                self.client.ui().open(PAGE_ID);
            }
            return;
        }
        if let Some(rest) = id.strip_prefix("ext:")
            && let Some((owner, orig)) = rest.split_once(':')
        {
            let cb = lock(&self.shared.inner).uis.get(owner).and_then(|u| u.on_input.clone());
            if let Some(cb) = cb {
                cb(orig, input);
            }
            return;
        }
        if let Some(rest) = id.strip_prefix("param:")
            && let Some((slot_id, param_id)) = rest.split_once(':')
            && let Input::Value(value) = input
        {
            self.mutate(|graph, reg, _| {
                let Some(slot) = graph.slot_mut(slot_id) else { return };
                let Some(ext) = slot.extension(reg) else { return };
                let Some(param) = ext.params.iter().find(|p| p.id == param_id) else { return };
                slot.values.insert(param.id.into(), param.repair(Some(value)));
            });
            return;
        }
        if id == "graph"
            && let Input::Graph(change) = input
        {
            let to_wire = |w: GraphWire| GWire::new(GPort::new(&w.from.node, w.from.number), GPort::new(&w.to.node, w.to.number));
            let mut err = None;
            match change {
                GraphChange::Connect(w) => {
                    self.mutate(|g, reg, lang| {
                        if let Err(e) = g.connect(reg, to_wire(w), lang) {
                            err = Some(e);
                        }
                    });
                }
                GraphChange::Disconnect(w) => self.mutate(|g, _, _| g.disconnect(&to_wire(w))),
                GraphChange::Add { kind, into } => self.mutate(|g, reg, _| {
                    let id = g.add(&kind);
                    if let Some(w) = into {
                        g.put_into(reg, &id, &to_wire(w));
                    }
                }),
                GraphChange::Put { node, into } => self.mutate(|g, reg, _| g.put_into(reg, &node, &to_wire(into))),
                GraphChange::Remove(node) => {
                    self.mutate(|g, reg, _| g.remove(reg, &node));
                    self.selected.take_if(|s| *s == node);
                }
                GraphChange::Select(node) => {
                    let open = self.selected.as_deref() == Some(node.as_str());
                    self.selected = (!open).then_some(node);
                }
            }
            if let Some(e) = err {
                self.client.ui().notify(e);
            }
        }
    }
}
