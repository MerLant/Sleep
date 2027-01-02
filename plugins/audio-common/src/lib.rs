//! Shared contract between `plugins/audio-graph` and every audio node plugin (`devices`,
//! `channel`, `aec`, `rnnoise`, `gigaedge`, `clarity`, `level`, `meter`, `soundpad`,
//! `video-audio`).
//!
//! The core client knows nothing of this crate: plugins discover each other through
//! [`sleep_plugin::Client::ext`].

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use sleep_plugin::events::{Events, Listener};
use sleep_plugin::ext::{Provided, Watching};
use sleep_plugin::ui::{self, Input, View};
use sleep_plugin::{Client, Plugin};

pub use sleep_plugin::ui::{Control, Param, chosen};

/// Build-matched schema hash for cross-plugin extension registration.
pub const SCHEMA: [u8; 16] = sleep_plugin::export::BUILD;
pub const TOPIC_NODES: &str = "audio.nodes";
pub const TOPIC_GRAPH: &str = "audio.graph";

pub const SAMPLE_RATE: u32 = 48_000;
/// Samples in a block: 10 ms.
pub const CHUNK: usize = 480;
/// Of inputs, and of outputs.
pub const MAX_PORTS: usize = 8;

/// 10 ms of sound, nominally -1 to 1.
pub type Samples = [f32; CHUNK];

/// Names (or translation keys) of [ports](Kind::inputs). Every port carries one channel.
pub type Ports = &'static [&'static str];
pub const MONO: Ports = &["port.mono"];
pub const STEREO: Ports = &["port.left", "port.right"];
/// For where sound ends: what comes to the first one is heard on both sides.
pub const MONO_OR_STEREO: Ports = &["port.mono", "port.left", "port.right"];

/// What a node works on: 10 ms at each of its inputs and outputs.
pub struct Block<'a> {
    /// As many as [`Kind::inputs`]. What several wires bring is added up; silence if none.
    pub inputs: &'a [Samples],
    /// As many as [`Kind::outputs`]. Silent until the node writes to them.
    pub outputs: &'a mut [Samples],
    /// What all playback nodes played in the previous tick (mono). Playback nodes write the mono
    /// mix they sent to their device here; other nodes read the sum of all of them (e.g. AEC).
    pub played: Samples,
    /// Graph slot id of this node instance (e.g. `"out"`, `"out-2"`).
    pub slot: &'a str,
}

impl<'a> Block<'a> {
    pub fn new(inputs: &'a [Samples], outputs: &'a mut [Samples]) -> Self {
        Self { inputs, outputs, played: [0.0; CHUNK], slot: "" }
    }

    /// Copies the first input to the first output, for nodes that change it in place.
    pub fn through(&mut self) -> &mut Samples {
        self.outputs[0] = self.inputs[0];
        &mut self.outputs[0]
    }
}

/// Handles the sound of one [`Source`].
pub trait Node: Send {
    /// All parameter values in declared order. First called before `process`.
    fn configure(&mut self, _values: &[f32]) {}
    /// Runs on the audio thread and must take far less than 10 ms.
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String>;
}

impl<F: FnMut(&mut Block<'_>) -> Result<(), String> + Send> Node for F {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self(block)
    }
}

/// Whose sound a node gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    /// The user, and nodes without an input.
    Microphone,
    /// Somebody else, with their user id and track name hash / voice key.
    Person(i64, u64),
    /// Local loopback, not tied to a room participant.
    Local(u64),
}

pub type Create = fn(&Path, Source) -> Result<Box<dyn Node>, String>;

/// Each received track runs separately. Local sources run with the microphone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Track {
    Microphone,
    People,
    Streams,
}

#[derive(Debug, Clone, Copy, Default)]
pub enum Role {
    #[default]
    Plain,
    Input(Track, Route),
    Source(&'static [Route]),
    Playback,
    Exit(&'static Exit),
}

/// Default wires, starting at this input of the destination. Separate creates
/// a new exit, optionally for viewers only.
#[derive(Debug, Clone, Copy)]
pub enum Route {
    Play(u32),
    Send(u32),
    Separate(u32, bool),
}

/// Metadata for an exit node.
#[derive(Debug)]
pub struct Exit {
    pub on_request: Option<Param>,
    pub media: &'static [(&'static str, f32)],
}

/// A kind of node that a plugin offers to `audio-graph`.
#[derive(Clone, Copy)]
pub struct Kind {
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    pub inputs: Ports,
    pub outputs: Ports,
    pub params: &'static [Param],
    pub role: Role,
    pub create: Create,
}

impl Kind {
    /// A plain node with one input and one output.
    pub const fn mono(id: &'static str, create: Create) -> Self {
        Self { id, name: id, about: "", inputs: MONO, outputs: MONO, params: &[], role: Role::Plain, create }
    }
}

// ---- telemetry & graph state ----

/// What all nodes have done with 10 ms of sound. Only active voices are included.
pub type Work = Arc<[Voice]>;

#[derive(Debug)]
pub struct Voice {
    pub id: u64,
    pub source: Source,
    pub track: Track,
    pub nodes: Vec<Ran>,
}

#[derive(Debug)]
pub struct Ran {
    pub node: Arc<str>,
    pub role: Role,
    pub took: std::time::Duration,
    pub inputs: Vec<Samples>,
    pub outputs: Vec<Samples>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub node: String,
    pub number: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wire {
    pub from: Port,
    pub to: Port,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeState {
    pub id: String,
    pub on: bool,
    pub values: BTreeMap<String, f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInfo {
    pub id: String,
    pub note: String,
    pub group: Option<String>,
    pub on_request: bool,
}

/// Extra UI elements a plugin attaches to the audio graph page (e.g. `meter`, `channel`).
#[derive(Clone, Default)]
pub struct AudioUi {
    pub before_graph: Vec<View>,
    pub after_graph: Vec<View>,
    pub cards: BTreeMap<String, Vec<View>>,
    pub on_input: Option<Arc<dyn Fn(&str, Input) + Send + Sync>>,
}

/// Guarded wrapper compiled into the owning plugin so panics are always caught on its side.
struct GuardedNode(Option<Box<dyn Node>>);

impl Node for GuardedNode {
    fn configure(&mut self, values: &[f32]) {
        if let Some(node) = &mut self.0 {
            let _ = catch_unwind(AssertUnwindSafe(|| node.configure(values)));
        }
    }

    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        let Some(node) = &mut self.0 else { return Err("node stopped".into()) };
        match catch_unwind(AssertUnwindSafe(|| node.process(block))) {
            Ok(res) => res,
            Err(_) => {
                self.0 = None;
                Err("plugin panicked".into())
            }
        }
    }
}

impl Drop for GuardedNode {
    fn drop(&mut self) {
        if let Some(node) = self.0.take() {
            let _ = catch_unwind(AssertUnwindSafe(|| drop(node)));
        }
    }
}

/// Payload registered under [`TOPIC_NODES`].
pub struct NodeOffer {
    pub directory: PathBuf,
    pub kinds: &'static [Kind],
    pub create: fn(&Kind, &Path, Source) -> Result<Box<dyn Node>, String>,
}

fn create_guarded(kind: &Kind, dir: &Path, source: Source) -> Result<Box<dyn Node>, String> {
    match catch_unwind(AssertUnwindSafe(|| (kind.create)(dir, source))) {
        Ok(Ok(node)) => Ok(Box::new(GuardedNode(Some(node)))),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("plugin panicked".into()),
    }
}

/// Offers `nodes` to `audio-graph` until the returned [`Provided`] handle is dropped.
#[must_use]
pub fn offer(client: &Client, nodes: &'static [Kind]) -> Provided {
    let offer = NodeOffer { directory: client.directory().to_path_buf(), kinds: nodes, create: create_guarded };
    client.ext().provide(TOPIC_NODES, SCHEMA, offer)
}

/// Plugin that only keeps its offered nodes alive.
pub struct NodesOnly(pub Provided);
impl Plugin for NodesOnly {}

/// Exports a plugin that only offers audio nodes.
#[macro_export]
macro_rules! export_nodes {
    ($nodes:expr) => {
        ::sleep_plugin::export!(|client| {
            let provided = $crate::offer(&client, $nodes);
            Ok(Box::new($crate::NodesOnly(provided)))
        });
    };
}

// ---- graph service ----

/// Service provided by `plugins/audio-graph` under [`TOPIC_GRAPH`].
pub trait GraphBackend: Send + Sync {
    fn node(&self, kind: &str) -> Option<NodeState>;
    fn configure(&self, kind: &str, param: &str, value: f32);
    fn graph_open(&self) -> bool;
    fn wires(&self) -> Vec<Wire>;
    fn exits(&self) -> Vec<ExitInfo>;
    fn watch(&self, listener: Events<Work>);
    fn add_voice(&self, source: Source, track: Track) -> u64;
    fn remove_voice(&self, id: u64);
    fn set_ui(&self, owner: &str, ui: AudioUi);
    fn clear_ui(&self, owner: &str);
}

/// Payload registered under [`TOPIC_GRAPH`].
pub struct GraphService(pub Arc<dyn GraphBackend>);

/// Keeps a voice pipeline alive in `audio-graph` until dropped.
pub struct VoiceGuard {
    id: u64,
    backend: Arc<dyn GraphBackend>,
}

impl VoiceGuard {
    pub fn start(backend: Arc<dyn GraphBackend>, source: Source, track: Track) -> Self {
        let id = backend.add_voice(source, track);
        Self { id, backend }
    }

    pub fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for VoiceGuard {
    fn drop(&mut self) {
        self.backend.remove_voice(self.id);
    }
}

/// Handle for any plugin that talks to `plugins/audio-graph`.
pub struct GraphClient {
    backend: Arc<Mutex<Option<Arc<dyn GraphBackend>>>>,
    _watch: Watching,
}

impl GraphClient {
    pub fn connect(client: &Client) -> Self {
        let backend: Arc<Mutex<Option<Arc<dyn GraphBackend>>>> = Arc::default();
        let shared = backend.clone();
        let ui_client = client.clone();
        let watch = client.ext().watch(TOPIC_GRAPH, SCHEMA, move |entries| {
            let found = entries.last().map(|e| unsafe { e.data.downcast_ref::<GraphService>() }.0.clone());
            *shared.lock().unwrap_or_else(PoisonError::into_inner) = found;
            ui_client.ui().redraw();
        });
        Self { backend, _watch: watch }
    }

    pub fn backend(&self) -> Option<Arc<dyn GraphBackend>> {
        self.backend.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn node(&self, kind: &str) -> Option<NodeState> {
        self.backend()?.node(kind)
    }

    pub fn configure(&self, kind: &str, param: &str, value: f32) {
        if let Some(b) = self.backend() {
            b.configure(kind, param, value);
        }
    }

    pub fn graph_open(&self) -> bool {
        self.backend().is_some_and(|b| b.graph_open())
    }

    pub fn wires(&self) -> Vec<Wire> {
        self.backend().map_or_default(|b| b.wires())
    }

    pub fn exits(&self) -> Vec<ExitInfo> {
        self.backend().map_or_default(|b| b.exits())
    }

    pub fn watch(&self, mut tell: impl FnMut(Work) + Send + 'static) -> Option<Listener<Work>> {
        let backend = self.backend()?;
        let listener = Listener::new(move |work| {
            let _ = catch_unwind(AssertUnwindSafe(|| tell(work)));
        });
        backend.watch(listener.events());
        Some(listener)
    }

    pub fn add_voice(&self, source: Source, track: Track) -> Option<VoiceGuard> {
        let backend = self.backend()?;
        let id = backend.add_voice(source, track);
        Some(VoiceGuard { id, backend })
    }

    pub fn set_ui(&self, owner: &str, ui: AudioUi) {
        if let Some(b) = self.backend() {
            b.set_ui(owner, ui);
        }
    }

    pub fn clear_ui(&self, owner: &str) {
        if let Some(b) = self.backend() {
            b.clear_ui(owner);
        }
    }
}

/// Helper to prefix all interactive ids in a `View` tree for embedded plugin UI.
pub fn prefix_ids(view: &mut View, prefix: &str) {
    if let Some(id) = &mut view.id {
        *id = format!("{prefix}{id}");
    }
    match &mut view.what {
        ui::What::Row(c) | ui::What::Column(c) | ui::What::Wrap(c) | ui::What::Layers(c) => {
            c.iter_mut().for_each(|v| prefix_ids(v, prefix));
        }
        ui::What::Graph(g) => {
            for card in &mut g.cards {
                card.body.iter_mut().for_each(|v| prefix_ids(v, prefix));
            }
        }
        _ => {}
    }
}
