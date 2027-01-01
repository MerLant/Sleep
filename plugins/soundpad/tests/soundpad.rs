//! The plugin as the client sees it: files go in through the page, sound comes out of the node.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};

use sleep_plugin::events::Listener;
use sleep_plugin::sound::{self, Block, CHUNK, Event, Node, Samples, Source};
use sleep_plugin::state::{self, State};
use sleep_plugin::ui::{self, Input, Part, What};
use sleep_plugin::{Action, Client, Plugin};
use sleep_plugin_soundpad::SLEEP_PLUGIN;

const NODE: &str = "soundpad";
const SILENCE: Samples = [0.0; CHUNK];

struct Pad {
    client: Client,
    plugin: Box<dyn Plugin>,
    node: Box<dyn Node>,
    actions: Receiver<Action>,
    _listener: Listener<Action>,
    root: PathBuf,
}

impl Pad {
    /// In a room, with the node switched on.
    fn new() -> Self {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let unique = COUNT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("sleep-soundpad-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let (tx, actions) = mpsc::channel();
        let listener = Listener::new(move |a| drop(tx.send(a)));
        let client = Client::new(listener.events(), root.clone(), root.join("data"));
        let plugin = (SLEEP_PLUGIN.exports.open)(client.clone()).unwrap();
        let Ok(Action::Sound(sound::Action::Offer([kind]))) = actions.try_recv() else { panic!("one node is offered") };
        assert_eq!((kind.id, kind.params.len()), (NODE, 1));
        let mut node = (kind.create)(&root, Source::Microphone).unwrap();
        node.configure(&[100.0]);
        let new = Self { client, plugin, node, actions, _listener: listener, root };
        new.show(|_| {});
        new
    }

    fn show(&self, change: impl FnOnce(&mut State)) {
        let node = state::Node { id: NODE.into(), on: true, values: [("volume".into(), 70.0)].into() };
        let mut state = State { room: Some(1), connected: true, nodes: vec![node], ..State::default() };
        change(&mut state);
        self.client.set_state(state.into());
    }

    fn file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn add(&mut self, files: impl Into<Vec<PathBuf>>) {
        self.plugin.input("add", Input::Files(files.into()));
    }

    fn click(&mut self, id: &str) {
        self.plugin.input(id, Input::Click);
    }

    /// What the user is told, if anything.
    fn notice(&self) -> Option<String> {
        match self.actions.try_recv() {
            Ok(Action::Ui(ui::Action::Notify(text))) => Some(text),
            Err(_) => None,
            Ok(_) => panic!("something else is wanted"),
        }
    }

    /// Hands the node what the page has sent it, as the client does.
    fn deliver(&mut self) {
        match self.actions.try_recv() {
            Ok(Action::Sound(sound::Action::Message { node, message })) if node == NODE => {
                self.node.event(Event::Message(message));
            }
            _ => panic!("nothing for the node"),
        }
    }

    fn play(&mut self, file: &str) {
        self.click(&format!("play:{file}"));
        self.deliver();
    }

    fn hear(&mut self) -> Samples {
        let mut output = [SILENCE];
        self.node.process(&mut Block { inputs: &[], outputs: &mut output, speech: 0.0 }).unwrap();
        output[0]
    }

    /// Everything until it is silent.
    fn hear_all(&mut self) -> Vec<f32> {
        std::iter::from_fn(|| Some(self.hear()).filter(|s| *s != SILENCE)).flatten().collect()
    }

    /// Sounds on the page, in order.
    fn sounds(&mut self) -> Vec<String> {
        let mut found = vec![];
        self.page()
            .view
            .walk(&mut |v| found.extend(v.id.as_deref().and_then(|id| id.strip_prefix("play:")).map(str::to_owned)));
        found
    }

    fn says(&mut self, text: &str) -> bool {
        let mut found = false;
        self.page().view.walk(&mut |v| found |= v.label().is_some_and(|l| l.contains(text)));
        found
    }

    fn page(&mut self) -> Part {
        self.plugin.view().remove(0)
    }
}

impl Drop for Pad {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A 16-bit WAV with the same in every channel.
fn wav(rate: u32, channels: u16, samples: impl ExactSizeIterator<Item = f32>) -> Vec<u8> {
    let size = samples.len() as u32 * u32::from(channels) * 2;
    let mut out = vec![];
    out.extend(b"RIFF");
    out.extend((36 + size).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(channels.to_le_bytes());
    out.extend(rate.to_le_bytes());
    out.extend((rate * u32::from(channels) * 2).to_le_bytes());
    out.extend((channels * 2).to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(size.to_le_bytes());
    for s in samples {
        (0..channels).for_each(|_| out.extend(((s * 32768.0) as i16).to_le_bytes()));
    }
    out
}

/// A 440 Hz tone at half of full scale.
fn tone(rate: u32, channels: u16, seconds: f32) -> Vec<u8> {
    let frames = 0..(rate as f32 * seconds) as usize;
    wav(rate, channels, frames.map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5))
}

/// The same value for this many samples.
fn steady(value: f32, samples: usize) -> Vec<u8> {
    wav(48_000, 1, std::iter::repeat_n(value, samples))
}

#[test]
fn any_rate_and_layout_sounds_the_same() {
    let mut pad = Pad::new();
    for (rate, channels) in [(48_000, 1), (44_100, 2), (22_050, 1)] {
        let name = format!("{rate}.wav");
        let file = pad.file(&name, &tone(rate, channels, 1.0));
        pad.add([file]);
        assert_eq!(pad.notice(), None);
        pad.play(&name);
        let heard = pad.hear_all();
        assert!(heard.len().abs_diff(48_000) <= CHUNK, "{rate}: {}", heard.len());
        let body = &heard[12_000..36_000];
        let rms = (body.iter().map(|s| s * s).sum::<f32>() / body.len() as f32).sqrt();
        assert!((rms - 0.353).abs() < 0.02, "{rate}: {rms}");
        let crossings = body.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        assert!((218..=222).contains(&crossings), "{rate}: {crossings}");
    }
}

#[test]
fn unusable_files_are_refused_and_do_not_hold_up_the_others() {
    let mut pad = Pad::new();
    let files = [
        pad.file("long.wav", &tone(8000, 1, 61.0)),
        pad.file("text.mp3", b"this is not a sound"),
        pad.file("empty.wav", &tone(8000, 1, 0.0)),
        pad.file("notes.txt", b"content"),
        pad.root.join("Нет.wav"),
        pad.file("Гонг.wav", &tone(8000, 1, 0.1)),
    ];
    pad.add(files);
    let notice = pad.notice().unwrap();
    let lines: Vec<_> = notice.lines().collect();
    assert_eq!(lines.len(), 5, "{notice}");
    for (line, name) in lines.iter().zip(["long.wav", "text.mp3", "empty.wav", "notes.txt", "Нет.wav"]) {
        assert!(line.starts_with(name), "{line}");
    }
    assert!(lines[0].contains("60 секунд") && lines[3].contains("mp3"), "{notice}");
    assert_eq!(pad.sounds(), ["Гонг.wav"]);
}

#[test]
fn sounds_are_copies_and_none_replaces_another() {
    let mut pad = Pad::new();
    let file = pad.file("Гонг.WAV", &steady(0.5, CHUNK));
    pad.add([file.clone()]);
    pad.add([file.clone()]);
    assert_eq!(pad.sounds(), ["Гонг 2.WAV", "Гонг.WAV"]);
    std::fs::remove_file(file).unwrap();
    pad.play("Гонг.WAV");
    assert!((pad.hear()[0] - 0.5).abs() < 1e-3);
}

#[test]
fn a_sound_is_removed_with_the_second_click() {
    let mut pad = Pad::new();
    let files = [pad.file("Гонг.wav", &steady(0.5, CHUNK)), pad.file("Звон.wav", &steady(0.5, CHUNK))];
    pad.add(files);
    pad.click("remove:Гонг.wav");
    pad.click("remove:Звон.wav");
    assert_eq!(pad.sounds(), ["Гонг.wav", "Звон.wav"], "one click each");
    pad.click("remove:Звон.wav");
    assert_eq!(pad.sounds(), ["Гонг.wav"]);
}

#[test]
fn overlapping_sounds_add_up_and_end() {
    let mut pad = Pad::new();
    let files = [pad.file("long.wav", &steady(0.125, CHUNK + 10)), pad.file("short.wav", &steady(0.25, CHUNK))];
    pad.add(files);
    pad.play("long.wav");
    pad.play("short.wav");
    assert_eq!(pad.hear(), [0.375; CHUNK]);
    let rest = pad.hear();
    assert_eq!((rest[9], rest[10]), (0.125, 0.0));
    assert_eq!(pad.hear(), SILENCE);
}

#[test]
fn a_sound_plays_until_it_is_stopped() {
    let mut pad = Pad::new();
    let file = pad.file("a.wav", &steady(0.5, CHUNK * 9));
    pad.add([file]);
    pad.play("a.wav");
    assert_ne!(pad.hear(), SILENCE);
    pad.click("stop");
    pad.deliver();
    assert_eq!(pad.hear(), SILENCE);
    // Leaving the room stops it, too.
    pad.play("a.wav");
    assert_ne!(pad.hear(), SILENCE);
    pad.node.event(Event::Stop);
    assert_eq!(pad.hear(), SILENCE);
}

#[test]
fn the_volume_is_on_the_page_and_changes_what_is_heard() {
    let mut pad = Pad::new();
    let mut shown = None;
    pad.page().view.walk(&mut |v| {
        if let (Some("volume"), What::Control { value, .. }) = (v.id.as_deref(), &v.what) {
            shown = Some(*value);
        }
    });
    assert_eq!(shown, Some(70.0));
    pad.plugin.input("volume", Input::Value(50.0));
    assert!(matches!(pad.actions.try_recv(),
        Ok(Action::Sound(sound::Action::Configure { node, param, value: 50.0 })) if node == NODE && param == "volume"));

    let file = pad.file("a.wav", &steady(0.5, CHUNK * 9));
    pad.add([file]);
    pad.play("a.wav");
    let loud = pad.hear()[0];
    pad.node.configure(&[50.0]);
    let quiet = pad.hear()[0];
    assert!(0.0 < quiet && quiet < loud, "{quiet}, {loud}");
    pad.node.configure(&[0.0]);
    assert_eq!(pad.hear(), SILENCE);
}

#[test]
fn the_page_opens_and_closes_with_the_button_of_the_room() {
    let mut pad = Pad::new();
    assert_eq!(pad.plugin.view().len(), 2, "a page and a button");
    pad.click("open");
    let Ok(Action::Ui(ui::Action::Open(page))) = pad.actions.try_recv() else { panic!("no page") };
    pad.show(|s| s.page = Some(page));
    pad.click("open");
    assert!(matches!(pad.actions.try_recv(), Ok(Action::Ui(ui::Action::Close))));
    // Without the node there is nothing to open.
    pad.show(|s| s.nodes[0].on = false);
    assert_eq!(pad.plugin.view().len(), 1);
}

#[test]
fn the_page_says_why_nothing_can_be_played() {
    let mut pad = Pad::new();
    assert!(!pad.says("Микрофон выключен"));
    pad.show(|s| s.muted = true);
    assert!(pad.says("Микрофон выключен"));
    pad.show(|s| s.nodes.clear());
    assert!(pad.says("Добавьте узел"));
    pad.show(|s| s.room = None);
    assert!(pad.says("Зайдите в голосовой канал"));
}
