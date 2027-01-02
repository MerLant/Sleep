//! Watching what others stream: a button for every stream beside the person, and the picture in
//! the middle of the window. The client brings and plays the sound that goes with it.

use std::ffi::c_void;
use std::sync::mpsc::{Receiver, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use sleep_plugin::state::{self, State};
use sleep_plugin::stream::{Codec, Incoming, Received};
use sleep_plugin::ui::{
    self, Align, Color, Input, Part, Region, Surface, View, column, icon, icon_button, layers, row, surface, text,
};
use sleep_plugin::{Client, Plugin};

const MONITOR_UP: &str = include_str!("../assets/icons/monitor-up.svg");

/// Decodes one stream and shows it. May be dropped on any thread.
pub trait Viewer: Send {
    /// Takes one picture. `time` is on a 90 kHz clock, and may start anew.
    /// After an error, the next one is a keyframe.
    fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String>;
    /// What it draws in, as for a [`Surface`]. Null if it sends pictures.
    fn view(&self) -> *mut c_void {
        std::ptr::null_mut()
    }
}

/// Runs on the main thread. If the flag is set, the viewer may have a view of its own;
/// otherwise it has to send pictures.
pub type Open = fn(bool, Pictures) -> Result<Box<dyn Viewer>, String>;

/// What a plugin can decode. It leaves all other streams alone.
pub type Decoders = &'static [(Codec, Open)];

/// What a viewer shows goes here, from any thread.
#[derive(Clone)]
pub struct Pictures {
    client: ui::Pictures,
    drawn: Arc<dyn Fn(u32, u32) + Send + Sync>,
}

impl Pictures {
    /// `drawn` gets the size of every picture that is shown.
    pub fn new(client: ui::Pictures, drawn: impl Fn(u32, u32) + Send + Sync + 'static) -> Self {
        Self { client, drawn: Arc::new(drawn) }
    }

    /// A picture for the client to draw: rows of `stride` bytes, 8-bit BGRA.
    pub fn send(&self, width: u32, height: u32, stride: u32, data: &[u8]) {
        self.client.send(width, height, stride, data);
        self.drawn(width, height);
    }

    /// The view shows pictures of this size: for the first one, and whenever
    /// the size changes.
    pub fn drawn(&self, width: u32, height: u32) {
        (self.drawn)(width, height);
    }
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- one stream ----

/// Queued access units are bounded: stale video is useless.
const QUEUE: usize = 30;
/// Everybody who watches gets the keyframes that one of them asks for.
const ASK_EVERY: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Status {
    size: Option<(u32, u32)>,
    paused: bool,
    failed: bool,
}

struct Unit {
    time: u64,
    data: Arc<[u8]>,
    keyframe: bool,
    contiguous: bool,
}

/// Empty until the client has a place for the picture.
type Slot = Mutex<Option<Box<dyn Viewer>>>;

/// Whose track, and its name.
type Stream = (i64, String);

/// Somebody's stream on the stage, until it is dropped.
struct Watching {
    stream: Stream,
    incoming: Arc<Incoming>,
    surface: Surface,
    status: Arc<Mutex<Status>>,
}

impl Watching {
    fn start(client: &Client, stream: Stream, open: Open) -> Result<Self, String> {
        let status = Arc::<Mutex<Status>>::default();
        let (units, queue) = sync_channel(QUEUE);
        let (own, known) = (client.clone(), status.clone());
        let mut lost = false;
        let get = move |received| match received {
            Received::Packet(p) => {
                let contiguous = p.contiguous && !lost;
                // Too slow to keep up: it goes on with a keyframe.
                lost = units.try_send(Unit { time: p.time, data: p.data, keyframe: p.keyframe, contiguous }).is_err();
            }
            Received::Paused(paused) => {
                lock(&known).paused = paused;
                own.ui().redraw();
            }
            Received::Ended => own.ui().redraw(),
        };
        let incoming = Arc::new(client.stream().receive(stream.0, stream.1.clone(), get));

        // The viewer belongs to the surface: the window may still hold its view when the
        // stream is over.
        let slot = Arc::<Slot>::default();
        let (viewer, (opened, news)) = (Arc::downgrade(&slot), channel());
        let (own, known) = (client.clone(), status.clone());
        let surface = Surface::new(move |native, pictures| {
            let (client, status) = (own.clone(), known.clone());
            let drawn = move |width, height| {
                if lock(&status).size.replace((width, height)) != Some((width, height)) {
                    client.ui().redraw();
                }
            };
            match open(native, Pictures::new(pictures, drawn)) {
                Ok(viewer) => {
                    let view = viewer.view();
                    let old = lock(&slot).replace(viewer);
                    drop(old);
                    let _ = opened.send(());
                    Ok(view)
                }
                Err(e) => {
                    lock(&known).failed = true;
                    let text = own.state().tf("watch.start_failed", &[("error", &e)]);
                    own.ui().notify(text);
                    own.ui().redraw();
                    Err(e)
                }
            }
        });
        let asks = Arc::downgrade(&incoming);
        let work = move || decode(&queue, &news, &viewer, &asks);
        std::thread::Builder::new().name("video-decode".into()).spawn(work).map_err(|e| e.to_string())?;
        Ok(Self { stream, incoming, surface, status })
    }

    fn is_over(&self) -> bool {
        self.incoming.is_over() || lock(&self.status).failed
    }
}

/// Until the stream or the surface is gone.
fn decode(units: &Receiver<Unit>, opened: &Receiver<()>, viewer: &Weak<Slot>, incoming: &Weak<Incoming>) {
    if opened.recv().is_err() {
        return;
    }
    let mut synced = false;
    let mut asked: Option<Instant> = None;
    while let Ok(unit) = units.recv() {
        // Another viewer knows nothing of what was before.
        let fresh = opened.try_iter().count() > 0;
        synced = unit.keyframe || (synced && unit.contiguous && !fresh);
        if synced {
            let Some(viewer) = viewer.upgrade() else { return };
            if let Some(viewer) = &mut *lock(&viewer)
                && let Err(e) = viewer.decode(&unit.data, unit.time)
            {
                eprintln!("video: {e}");
                synced = false;
            }
        }
        if !synced && asked.is_none_or(|t| t.elapsed() > ASK_EVERY) {
            asked = Some(Instant::now());
            if let Some(incoming) = incoming.upgrade() {
                incoming.request_keyframe();
            }
        }
    }
}

// ---- what the user sees ----

/// After this, a click is forgotten if the user has not gone to the room: they were asked
/// whether to, and have stayed.
const PATIENCE: Duration = Duration::from_secs(30);

/// Everything there is to watching, for a plugin that has [`Decoders`].
pub struct Watcher {
    decoders: Decoders,
    client: Client,
    watching: Option<Watching>,
    /// Whose stream to open as soon as the room is connected, and since when.
    wanted: Option<(Stream, Instant)>,
}

/// What video tracks this person streams, and the room they are in.
fn streams(state: &State, user: i64) -> Option<(i64, Vec<&state::Track>)> {
    let person = state.people.iter().find(|p| p.id == user)?;
    let voice = person.voice.as_ref()?;
    let videos = voice.tracks.iter().filter(|t| t.codec.is_video()).collect();
    Some((voice.room, videos))
}

/// What this stream is, and the room in which it is.
fn find<'a>(state: &'a State, (user, name): &(i64, String)) -> Option<(i64, &'a state::Track)> {
    let (room, all) = streams(state, *user)?;
    Some((room, all.into_iter().find(|t| t.name == *name)?))
}

impl Watcher {
    pub fn new(decoders: Decoders, client: Client) -> Self {
        Self { decoders, client, watching: None, wanted: None }
    }

    /// `None` if it is nothing for this plugin.
    fn opens(&self, track: &state::Track) -> Option<Open> {
        self.decoders.iter().find(|(codec, _)| *codec == track.codec).map(|(_, open)| *open)
    }

    fn watched(&self) -> Option<&Stream> {
        self.watching.as_ref().map(|w| &w.stream)
    }

    /// Opens somebody's stream, and goes to their room if we are not there.
    fn watch(&mut self, stream: Stream) {
        let state = self.client.state();
        let Some((room, picture)) = find(&state, &stream) else { return };
        let Some(open) = self.opens(picture) else { return };
        if state.room != Some(room) || !state.connected {
            self.wanted = Some((stream, Instant::now()));
            if state.room != Some(room) {
                self.client.ui().join(room);
            }
            return;
        }
        self.wanted = None;
        // The old one ends first: there is one place for the picture.
        self.watching = None;
        match Watching::start(&self.client, stream, open) {
            Ok(watching) => {
                self.watching = Some(watching);
                self.client.ui().show_stage();
            }
            Err(e) => {
                let text = state.tf("watch.start_failed", &[("error", &e)]);
                self.client.ui().notify(text);
            }
        }
    }

    fn watch_if_wanted(&mut self, state: &State) {
        let Some((stream, since)) = self.wanted.clone() else { return };
        match find(state, &stream).map(|(room, _)| room) {
            None => self.wanted = None,
            Some(room) if state.room == Some(room) && state.connected => self.watch(stream),
            Some(room) if state.room != Some(room) && since.elapsed() > PATIENCE => self.wanted = None,
            Some(_) => {}
        }
    }

    /// Shows that there is a stream, and opens it. `which` tells it from others of the person.
    fn switch(&self, state: &State, stream: &Stream, room: i64, which: &str) -> View {
        let watching = self.watched() == Some(stream);
        let what = match (watching, state.stage, state.room == Some(room)) {
            (true, true, _) => state.t("watch.close_stream"),
            (true, false, _) => state.t("watch.return_stream"),
            (_, _, true) if self.wanted.as_ref().is_some_and(|(wanted, _)| wanted == stream) => {
                state.t("watch.connecting_stream")
            }
            (_, _, true) => state.t("watch.watch_stream"),
            (_, _, false) => state.t("watch.join_and_watch"),
        };
        let (user, name) = stream;
        let tone = if watching { Color::Voice } else { Color::Moon };
        let symbol = icon(MONITOR_UP).text_size(12.0).color(tone);
        let switch = row([symbol])
            .gap(0.0)
            .paddings(4.0, 3.0)
            .radius(4.0)
            .tooltip(format!("{what}{which}"))
            .id(format!("watch:{user}:{name}"));
        switch.border(if watching { Color::Voice } else { Color::Line })
    }

    fn stage(&self, state: &State, watching: &Watching) -> View {
        let user = watching.stream.0;
        let Status { size, paused, .. } = *lock(&watching.status);
        let name = state.people.iter().find(|p| p.id == user).map_or("", |p| &p.name);
        let title = match size {
            Some((width, height)) => format!("{name} · {width}×{height}"),
            None => name.to_owned(),
        };
        let waiting = (size.is_none() && !paused).then(|| {
            let hint = text(state.t("watch.waiting_video")).color(Color::Muted);
            row([hint]).justify(Align::Center).grow()
        });
        let picture = layers(std::iter::once(surface(watching.surface.clone())).chain(waiting));
        let picture = picture.background(Color::Rgba(0x0000_00ff)).grow();
        let hint = state.t("watch.paused_hint");
        let hint = paused.then(|| row([text(hint).color(Color::Moon)]).paddings(16.0, 8.0).background(Color::Panel));
        let start = [icon(MONITOR_UP).color(Color::Moon), text(title.clone()).cut().grow().tooltip(title)];
        let close = icon_button("close", "x", state.t("watch.close")).small();
        let bar = row(start.into_iter().chain([close]));
        let bar = bar.height(40.0).paddings(16.0, 0.0);
        column([picture].into_iter().chain(hint).chain([bar])).gap(0.0).grow()
    }
}

impl Plugin for Watcher {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        self.watching.take_if(|w| w.is_over());
        self.watch_if_wanted(&state);
        let mut parts = vec![];
        for person in state.people.iter().filter(|p| Some(p.id) != state.me) {
            let user = person.id;
            let Some((room, all)) = streams(&state, user) else { continue };
            // Counted with those for other plugins, which may have buttons as well.
            for (i, stream) in all.iter().enumerate().filter(|(_, s)| self.opens(s).is_some()) {
                let which = if all.len() > 1 { format!(" {}", i + 1) } else { String::new() };
                let switch = self.switch(&state, &(user, stream.name.clone()), room, &which);
                parts.push(Part::after(Region::Participant(user), switch));
            }
        }
        parts.extend(self.watching.as_ref().map(|w| Part::stage(self.stage(&state, w))));
        parts
    }

    fn input(&mut self, id: &str, _: Input) {
        let (what, rest) = id.split_once(':').unwrap_or((id, ""));
        let (user, name) = rest.split_once(':').unwrap_or((rest, ""));
        let target = (user.parse().unwrap_or_default(), name.to_owned());
        match what {
            "close" => self.watching = None,
            "watch" if self.watched() != Some(&target) => self.watch(target),
            "watch" if self.client.state().stage => self.watching = None,
            "watch" => self.client.ui().show_stage(),
            _ => {}
        }
    }
}
