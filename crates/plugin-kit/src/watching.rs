//! Watching what others stream: a button for every stream beside the person, the picture in the
//! middle of the window, and how loud it is. The sound of a picture is the one with the same
//! note, as [`showing`](crate::showing) sends them.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use sleep_plugin::state::{self, State};
use sleep_plugin::stream::{Codec, Content, Incoming, Received};
use sleep_plugin::ui::{
    self, Align, Color, Input, Look, Part, Region, Surface, View, button, column, icon, icon_button, layers, note, row,
    slider, surface, text,
};
use sleep_plugin::{Client, Plugin};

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

/// Whose stream, and its number.
type Stream = (i64, u64);

/// Somebody's stream on the stage, until it is dropped.
struct Watching {
    stream: Stream,
    incoming: Arc<Incoming>,
    /// With its number.
    sound: Option<(u64, Incoming)>,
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
            Received::Picture(p) => {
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
        let incoming = Arc::new(client.stream().receive(stream.0, stream.1, get));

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
                    own.ui().notify(format!("Просмотр не запущен: {e}"));
                    own.ui().redraw();
                    Err(e)
                }
            }
        });
        let asks = Arc::downgrade(&incoming);
        let work = move || decode(&queue, &news, &viewer, &asks);
        std::thread::Builder::new().name("video-decode".into()).spawn(work).map_err(|e| e.to_string())?;
        Ok(Self { stream, sound: None, incoming, surface, status })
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

// ---- how loud everybody is ----

const NORMAL: u32 = 100;
const LOUDEST: u32 = 200;

/// In percent, by server and person: ids mean something only together with their server.
struct Volumes {
    file: PathBuf,
    changed: BTreeMap<(String, i64), u32>,
}

impl Volumes {
    fn read(file: PathBuf) -> Self {
        let line = |line: &str| {
            let mut parts = line.rsplitn(3, ' ');
            let (volume, user) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
            Some(((parts.next()?.to_owned(), user), volume))
        };
        let changed = std::fs::read_to_string(&file).unwrap_or_default().lines().filter_map(line).collect();
        Self { file, changed }
    }

    fn get(&self, server: &str, user: i64) -> u32 {
        self.changed.get(&(server.to_owned(), user)).copied().unwrap_or(NORMAL).min(LOUDEST)
    }

    fn set(&mut self, server: &str, user: i64, volume: u32) {
        if self.changed.insert((server.to_owned(), user), volume) == Some(volume) {
            return;
        }
        let lines = self.changed.iter().map(|((server, user), volume)| format!("{server} {user} {volume}\n"));
        let made = self.file.parent().map_or(Ok(()), std::fs::create_dir_all);
        if let Err(e) = made.and_then(|()| std::fs::write(&self.file, lines.collect::<String>())) {
            eprintln!("the volume is not remembered: {e}");
        }
    }
}

/// Squared: closer to how loudness is perceived. 200 % are 12 dB.
fn gain(percent: u32) -> f32 {
    (percent as f32 / NORMAL as f32).powi(2)
}

// ---- what the user sees ----

/// After this, a click is forgotten if the user has not gone to the room: they were asked
/// whether to, and have stayed.
const PATIENCE: Duration = Duration::from_secs(30);

/// Everything there is to watching, for a plugin that has [`Decoders`].
pub struct Watcher {
    decoders: Decoders,
    client: Client,
    volumes: Volumes,
    watching: Option<Watching>,
    /// Whose stream to open as soon as the room is connected, and since when.
    wanted: Option<(Stream, Instant)>,
}

/// What this person streams, and the room they are in.
fn streams(state: &State, user: i64) -> Option<(i64, &[state::Stream])> {
    let person = state.people.iter().find(|p| p.id == user)?;
    person.voice.as_ref().map(|v| (v.room, &*v.streams))
}

/// What this stream is, and the room in which it is.
fn find(state: &State, (user, number): Stream) -> Option<(i64, &state::Stream)> {
    let (room, all) = streams(state, user)?;
    Some((room, all.iter().find(|s| s.number == number)?))
}

/// The number of the sound that belongs to this picture.
fn sound_of(all: &[state::Stream], picture: &state::Stream) -> Option<u64> {
    let it = |s: &&state::Stream| s.content == Content::Sound && !s.note.is_empty() && s.note == picture.note;
    all.iter().find(it).map(|s| s.number)
}

impl Watcher {
    pub fn new(decoders: Decoders, client: Client) -> Self {
        let volumes = Volumes::read(client.data().join("volumes"));
        Self { decoders, client, volumes, watching: None, wanted: None }
    }

    /// `None` if it is nothing for this plugin.
    fn opens(&self, stream: &state::Stream) -> Option<Open> {
        self.decoders.iter().find(|(codec, _)| Content::Picture(*codec) == stream.content).map(|(_, open)| *open)
    }

    fn watched(&self) -> Option<Stream> {
        self.watching.as_ref().map(|w| w.stream)
    }

    /// Opens somebody's stream, and goes to their room if we are not there.
    fn watch(&mut self, stream: Stream) {
        let state = self.client.state();
        let Some((room, picture)) = find(&state, stream) else { return };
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
                self.listen(&state);
            }
            Err(e) => self.client.ui().notify(format!("Просмотр не запущен: {e}")),
        }
    }

    /// The sound may begin and end while the picture goes on.
    fn listen(&mut self, state: &State) {
        let Some(watching) = &mut self.watching else { return };
        let user = watching.stream.0;
        let number = find(state, watching.stream).and_then(|(_, p)| sound_of(streams(state, user)?.1, p));
        if watching.sound.as_ref().map(|(number, _)| *number) != number {
            watching.sound = number.map(|number| {
                let incoming = self.client.stream().receive(user, number, |_| {});
                incoming.set_volume(gain(self.volumes.get(&state.server, user)));
                (number, incoming)
            });
        }
    }

    fn watch_if_wanted(&mut self, state: &State) {
        let Some((stream, since)) = self.wanted else { return };
        match find(state, stream).map(|(room, _)| room) {
            None => self.wanted = None,
            Some(room) if state.room == Some(room) && state.connected => self.watch(stream),
            Some(room) if state.room != Some(room) && since.elapsed() > PATIENCE => self.wanted = None,
            Some(_) => {}
        }
    }

    fn set_volume(&mut self, user: i64, volume: u32) {
        let volume = volume.min(LOUDEST);
        self.volumes.set(&self.client.state().server, user, volume);
        let watching = self.watching.as_ref().filter(|w| w.stream.0 == user);
        if let Some((_, sound)) = watching.and_then(|w| w.sound.as_ref()) {
            sound.set_volume(gain(volume));
        }
    }

    /// Shows that there is a stream, and opens it. `which` tells it from others of the person.
    fn switch(&self, state: &State, stream: Stream, room: i64, which: &str) -> View {
        let watching = self.watched() == Some(stream);
        let what = match (watching, state.stage, state.room == Some(room)) {
            (true, true, _) => "Закрыть стрим",
            (true, false, _) => "Вернуться к стриму",
            (_, _, true) if self.wanted.is_some_and(|(wanted, _)| wanted == stream) => "Подключаюсь к стриму",
            (_, _, true) => "Смотреть стрим",
            (_, _, false) => "Войти в комнату и смотреть стрим",
        };
        let (user, number) = stream;
        let tone = if watching { Color::Voice } else { Color::Moon };
        let symbol = icon("monitor-up").text_size(12.0).color(tone);
        let switch = row([symbol])
            .gap(0.0)
            .paddings(4.0, 3.0)
            .radius(4.0)
            .tooltip(format!("{what}{which}"))
            .id(format!("watch:{user}:{number}"));
        switch.border(if watching { Color::Voice } else { Color::Line })
    }

    /// `place` tells the two of them apart.
    fn fader(&self, state: &State, place: &str, user: i64) -> [View; 2] {
        let volume = self.volumes.get(&state.server, user);
        let level = slider(format!("{place}:{user}"), volume as f32, (0.0, LOUDEST as f32), 5.0);
        let reset = button(format!("reset:{user}"), format!("{volume} %")).small().look(Look::Plain);
        [level, row([reset.tooltip("Вернуть 100 %")]).width(56.0).justify(Align::End)]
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
            let hint = text("Ждём картинку…").color(Color::Muted);
            row([hint]).justify(Align::Center).grow()
        });
        let picture = layers(std::iter::once(surface(watching.surface.clone())).chain(waiting));
        let picture = picture.background(Color::Rgba(0x0000_00ff)).grow();
        let hint = "Картинка на паузе: не хватает скорости интернета. Звук идёт, картинка вернётся сама";
        let hint = paused.then(|| row([text(hint).color(Color::Moon)]).paddings(16.0, 8.0).background(Color::Panel));
        let sound = watching.sound.as_ref().map(|_| {
            let [level, volume] = self.fader(state, "stage-volume", user);
            [icon("volume-2").text_size(14.0).color(Color::Faint).tooltip("Звук стрима"), level.width(130.0), volume]
        });
        let start = [icon("monitor-up").color(Color::Moon), text(title.clone()).cut().grow().tooltip(title)];
        let close = icon_button("close", "x", "Закрыть").small();
        let bar = row(start.into_iter().chain(sound.into_iter().flatten()).chain([close]));
        let bar = bar.height(40.0).paddings(16.0, 0.0);
        column([picture].into_iter().chain(hint).chain([bar])).gap(0.0).grow()
    }
}

impl Plugin for Watcher {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        self.watching.take_if(|w| w.is_over());
        self.watch_if_wanted(&state);
        self.listen(&state);
        let mut parts = vec![];
        for person in state.people.iter().filter(|p| Some(p.id) != state.me) {
            let user = person.id;
            let Some((room, all)) = streams(&state, user) else { continue };
            // Counted with those for other plugins, which may have buttons as well.
            let pictures: Vec<_> = all.iter().filter(|s| matches!(s.content, Content::Picture(_))).collect();
            let mut sound = false;
            for (i, stream) in pictures.iter().enumerate().filter(|(_, s)| self.opens(s).is_some()) {
                sound |= sound_of(all, stream).is_some();
                let which = if pictures.len() > 1 { format!(" {}", i + 1) } else { String::new() };
                let switch = self.switch(&state, (user, stream.number), room, &which);
                parts.push(Part::after(Region::Participant(user), switch));
            }
            if sound && state.room == Some(room) {
                let title =
                    row([icon("monitor-up").text_size(14.0).color(Color::Faint), note("Стрим").color(Color::Text)]);
                let [level, volume] = self.fader(&state, "volume", user);
                // In line with the client's own volumes above it.
                let level = row([level.grow()]).paddings(8.0, 0.0).grow();
                let fader = row([level, volume]).gap(4.0).height(28.0);
                parts.push(Part::after(Region::PersonMenu(user), column([title, fader]).gap(0.0)));
            }
        }
        parts.extend(self.watching.as_ref().map(|w| Part::stage(self.stage(&state, w))));
        parts
    }

    fn input(&mut self, id: &str, input: Input) {
        let (what, user) = id.split_once(':').unwrap_or((id, ""));
        let (user, number) = user.split_once(':').unwrap_or((user, ""));
        let (user, number) = (user.parse().unwrap_or_default(), number.parse().unwrap_or_default());
        match (what, input) {
            ("close", _) => self.watching = None,
            ("watch", _) if self.watched() != Some((user, number)) => self.watch((user, number)),
            ("watch", _) if self.client.state().stage => self.watching = None,
            ("watch", _) => self.client.ui().show_stage(),
            ("reset", _) => self.set_volume(user, NORMAL),
            ("volume" | "stage-volume", Input::Value(volume)) => self.set_volume(user, volume.round().max(0.0) as u32),
            _ => {}
        }
    }
}
