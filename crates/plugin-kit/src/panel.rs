//! The usual button and [page](PAGE) for sharing a screen: the source, the sound, the size
//! and the frame rate, and [options](Offer::options) of the plugin's own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use sleep_plugin::sound::{Control, Param};
use sleep_plugin::stream::Codec;
use sleep_plugin::ui::{
    Align, Color, Image, Input, Look, Part, Region, View, button, choice, column, icon, icon_button, image, note,
    param, row, section, slider, text, wrap,
};
use sleep_plugin::{Client, Plugin};

use crate::capture::{Kind, Request, Source, Start};
use crate::programs::{App, Listen, Sound, Sounds};
use crate::showing::Showing;

/// The id of the page.
pub const PAGE: &str = "share";

/// What the page remembers, by name.
type Values = BTreeMap<String, String>;

/// What a plugin has for its [`SharePage`].
#[derive(Clone, Copy)]
pub struct Offer {
    /// Everything that can be shown, screens first. May be slow and may ask the user
    /// for permission.
    pub sources: fn() -> Result<Vec<Source>, String>,
    pub start: Start,
    /// Of what `start` sends.
    pub codec: Codec,
    /// Without it, nothing is heard.
    pub sound: Option<Sound>,
    /// Names with the largest width and height. At first, the first one is chosen.
    pub sizes: &'static [(&'static str, (u32, u32))],
    /// Frames per second. At first, the last one is chosen.
    pub rates: &'static [u32],
    /// More to set. The values come in [`Request::options`]: see [`option`].
    pub options: &'static [Param],
}

/// The value of one of the [options](Offer::options).
pub fn option(options: &BTreeMap<String, String>, param: &Param) -> f32 {
    param.repair(options.get(param.id).and_then(|v| v.parse().ok()))
}

/// Shows the screen, too. A plugin with more to draw wraps it in a [`Plugin`] of its own.
pub struct SharePage {
    offer: Offer,
    client: Client,
    /// Where the choices are kept.
    file: PathBuf,
    /// Only while the page is open: looking for windows takes a while, and may ask the
    /// user for permission.
    basics: Option<Basics>,
    showing: Option<Showing>,
}

impl SharePage {
    pub fn new(offer: Offer, client: Client) -> Self {
        let file = client.data().join("share");
        Self { offer, client, file, basics: None, showing: None }
    }
}

impl Plugin for SharePage {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        // Never goes on in another room.
        self.showing.take_if(|s| s.is_over() || state.room != Some(s.room()));
        let (shown, open) = (self.showing.as_ref().map(Showing::shown), state.page.as_deref() == Some(PAGE));
        // It never stops anything by itself: that is on the page it opens.
        let tooltip = if shown.is_some() {
            "Вы показываете экран: настроить или остановить"
        } else {
            "Показать экран"
        };
        let switch = icon_button("open", "monitor-up", tooltip).chosen(open).enabled(state.connected);
        let switch = if shown.is_some() { switch.look(Look::Danger) } else { switch };
        let mut parts = vec![Part::before(Region::Switches, switch)];
        if let Some(me) = state.me.filter(|_| state.streaming) {
            let mark = icon("monitor-up").text_size(14.0).color(Color::Moon).tooltip("Вы показываете экран");
            parts.push(Part::after(Region::Participant(me), mark));
        }
        if !open {
            self.basics = None;
            return parts;
        }
        if state.room.is_none() {
            self.client.ui().close();
        }
        let new = || Basics::open(self.offer, &read(&self.file), shown.as_ref());
        let basics = self.basics.get_or_insert_with(new);
        let label = if shown.is_some() { "Переключить показ" } else { "Начать показ" };
        let news = basics.request().is_some_and(|r| shown.as_ref() != Some(&r));
        let start = button("start", label).look(Look::Primary).enabled(news);
        let hint = shown.is_some().then(|| note("Качество и звук меняются сразу, другое окно — по кнопке"));
        let stop = shown.is_some().then(|| button("stop", "Остановить").with_icon("monitor-off").look(Look::Danger));
        let buttons = row(stop.into_iter().chain([start])).justify(Align::End);
        let bottom = column(hint.into_iter().chain([buttons])).padding(16.0);
        let line = row([]).height(1.0).background(Color::Line);
        let all = column(basics.view()).gap(16.0).padding(16.0).grow().scroll();
        let page = column([all, line, bottom]).gap(0.0).grow();
        parts.push(Part::page(PAGE, "Показ экрана", page));
        parts
    }

    fn input(&mut self, id: &str, input: Input) {
        let state = self.client.state();
        match id {
            "open" if state.page.as_deref() == Some(PAGE) => return self.client.ui().close(),
            "open" => return self.client.ui().open(PAGE),
            "stop" => {
                self.showing = None;
                return self.client.ui().close();
            }
            _ => {}
        }
        let Some(basics) = &mut self.basics else { return };
        if id == "start" {
            let (Some(request), Some(room)) = (basics.request(), state.room) else { return };
            let sounds = basics.sounds();
            self.client.ui().close();
            match &self.showing {
                Some(showing) => showing.change(request, sounds),
                None => {
                    let Offer { start, codec, sound, .. } = self.offer;
                    self.showing = Some(Showing::start(&self.client, room, (start, codec), sound, request, sounds));
                }
            }
            return;
        }
        let known = basics.values();
        basics.input(id, input);
        let values = basics.values();
        if values != known {
            write(&self.file, &values);
        }
        if let Some(showing) = &self.showing {
            // The quality and the sound change at once. Another window waits for a click on
            // the button, or a slip would show the others something private.
            let shown = showing.shown();
            let same = basics.request().filter(|r| r.source == shown.source);
            showing.change(same.unwrap_or(shown), basics.sounds());
        }
    }
}

/// A name and a value in every line. A value with several lines has its name in each.
fn read(file: &Path) -> Values {
    let mut values = Values::new();
    for (name, line) in std::fs::read_to_string(file).unwrap_or_default().lines().filter_map(|l| l.split_once(' ')) {
        let value = values.entry(name.to_owned()).or_default();
        if !value.is_empty() {
            value.push('\n');
        }
        value.push_str(line);
    }
    values
}

fn write(file: &Path, values: &Values) {
    let lines = values.iter().flat_map(|(name, value)| value.lines().map(move |line| format!("{name} {line}\n")));
    let written = file.parent().map_or(Ok(()), std::fs::create_dir_all);
    if let Err(e) = written.and_then(|()| std::fs::write(file, lines.collect::<String>())) {
        eprintln!("the choices are not remembered: {e}");
    }
}

pub const SIZES: &[(&str, (u32, u32))] = &[("1080p", (1920, 1080)), ("1440p", (2560, 1440)), ("4K", (3840, 2160))];
pub const RATES: &[u32] = &[30, 60];

const ADAPTIVE: Param =
    Param { id: "adaptive", name: "Подстраивать под сеть", initial: 1.0, control: Control::Switch };

/// Size of a picture in the list of sources.
const CARD: (f32, f32) = (208.0, 117.0);
/// Of the sound, in percent.
const FULL: u32 = 100;

#[derive(Clone, Copy)]
struct Level {
    heard: bool,
    volume: u32,
}

struct Basics {
    offer: Offer,
    sources: Vec<Source>,
    apps: Vec<App>,
    /// Why there are no sources or no programs.
    failed: [Option<String>; 2],
    source: Option<String>,
    /// The source that is shown already. It may be missing in the list, such as a window on
    /// another desktop.
    shown: Option<String>,
    /// Muting keeps the last volume.
    levels: BTreeMap<Listen, Level>,
    size: usize,
    rate: usize,
    adaptive: bool,
    /// Of the plugin's own options, in order.
    options: Vec<f32>,
}

impl Basics {
    fn open(offer: Offer, values: &Values, shown: Option<&Request>) -> Self {
        let value = |name: &str| values.get(name).map(String::as_str);
        let size = offer.sizes.iter().position(|(name, size)| match shown {
            Some(shown) => *size == (shown.max_width, shown.max_height),
            None => value("size") == Some(name),
        });
        let rate = offer.rates.iter().position(|r| match shown {
            Some(shown) => *r == shown.fps,
            None => value("rate") == Some(&r.to_string()),
        });
        let read = |(on, volume): (&str, &str)| {
            Some(Level { heard: on == "on", volume: volume.parse::<u32>().ok()?.min(FULL) })
        };
        let everything = value("everything")
            .and_then(|line| line.split_once(' '))
            .and_then(read)
            .map(|level| (Listen::Everything, level));
        let apps = value("apps").unwrap_or_default().lines().filter_map(|line| {
            let (on, rest) = line.split_once(' ')?;
            let (volume, id) = rest.split_once(' ')?;
            Some((Listen::App(id.to_owned()), read((on, volume))?))
        });
        let mut basics = Self {
            offer,
            sources: vec![],
            apps: vec![],
            failed: [None, None],
            source: shown.map(|s| s.source.clone()),
            shown: shown.map(|s| s.source.clone()),
            levels: everything.into_iter().chain(apps).collect(),
            size: size.unwrap_or(0),
            rate: rate.unwrap_or(offer.rates.len().saturating_sub(1)),
            options: offer.options.iter().map(|p| option(shown.map_or(values, |s| &s.options), p)).collect(),
            adaptive: shown.map_or(value(ADAPTIVE.id) != Some("off"), |s| s.adaptive),
        };
        basics.look();
        basics
    }

    /// Looks what there is now. The choice holds as far as it is still there.
    fn look(&mut self) {
        self.failed = [None, None];
        match (self.offer.sources)() {
            Ok(sources) => self.sources = sources,
            Err(e) => (self.sources, self.failed[0]) = (vec![], Some(e)),
        }
        let (sources, shown) = (&self.sources, &self.shown);
        let there = |id: &String| shown.as_ref() == Some(id) || sources.iter().any(|s| s.id == *id);
        self.source = self.source.take().filter(there);
        let Some(sound) = self.offer.sound else { return self.levels.clear() };
        match (sound.apps)() {
            Ok(apps) => self.apps = apps,
            Err(e) => return (self.apps, self.failed[1]) = (vec![], Some(e)),
        }
        for (sound, level) in &mut self.levels {
            if let Listen::App(id) = sound {
                level.heard &= self.apps.iter().any(|a| a.id == *id);
            }
        }
    }

    fn level(&self, sound: &Listen) -> Level {
        self.levels.get(sound).copied().unwrap_or(Level { heard: false, volume: FULL })
    }

    /// The whole computer and individual programs are mutually exclusive.
    fn toggle(&mut self, sound: Listen) {
        let mut level = self.level(&sound);
        level.heard = !level.heard;
        if level.heard {
            for (other, current) in &mut self.levels {
                current.heard &= (*other == Listen::Everything) == (sound == Listen::Everything);
            }
        }
        self.levels.insert(sound, level);
    }

    /// What a source sounds like, with a name for it. `None` if it cannot be captured.
    fn sound_of(&self, source: &Source) -> Option<(Listen, &str)> {
        self.offer.sound?;
        match &source.kind {
            Kind::Screen => Some((Listen::Everything, "компьютера")),
            Kind::Window(app) => {
                let app = self.apps.iter().find(|a| Some(&a.id) == app.as_ref())?;
                Some((Listen::App(app.id.clone()), &app.name))
            }
        }
    }

    /// The sound that an element is for: `of:` and a source, or `app:` and a program.
    /// Several windows have the same sound, but each has a slider of its own.
    fn sound_at(&self, place: &str) -> Option<Listen> {
        match place.split_once(':')? {
            ("of", id) => Some(self.sound_of(self.sources.iter().find(|s| s.id == id)?)?.0),
            ("app", id) => Some(Listen::App(id.to_owned())),
            _ => None,
        }
    }

    /// Tells that a change here is a change for others in the list.
    fn shared(&self, sound: &Listen, name: &str) -> Option<View> {
        let same = self.sources.iter().filter(|s| self.sound_of(s).is_some_and(|(s, _)| s == *sound));
        let text = match sound {
            Listen::Everything => "Звук общий для всех экранов".to_owned(),
            Listen::App(_) => format!("Звук общий для всех окон {name}"),
        };
        (same.count() > 1).then(|| icon("link").text_size(12.0).color(Color::Muted).tooltip(text))
    }

    /// How loud something is, to be changed.
    fn fader(&self, place: &str, sound: &Listen, name: &str) -> View {
        let Level { volume, heard } = self.level(sound);
        let (symbol, verb) = if heard { ("volume-2", "Выключить") } else { ("volume-x", "Включить") };
        let switch = icon_button(format!("mute:{place}"), symbol, format!("{verb} звук {name}")).small();
        let level = slider(format!("volume:{place}"), volume as f32, (0.0, FULL as f32), 5.0).enabled(heard);
        let number =
            row([note(format!("{volume} %"))]).width(40.0).justify(Align::End).opacity(if heard { 1.0 } else { 0.5 });
        let shared = self.shared(sound, name);
        row([switch].into_iter().chain(shared).chain([level.grow(), number])).width(CARD.0).height(28.0)
    }

    /// What will be heard, and the programs that have no window to choose.
    fn sound(&self) -> View {
        if self.offer.sound.is_none() {
            return section("Звук", [note("Этот плагин не умеет передавать звук")]);
        }
        let names = self.apps.iter().filter(|a| self.level(&Listen::App(a.id.clone())).heard).map(|a| a.name.as_str());
        let names = names.collect::<Vec<_>>().join(", ");
        let heard = if self.level(&Listen::Everything).heard {
            "Зрители слышат весь компьютер, кроме Sleep".to_owned()
        } else if names.is_empty() {
            "Зрители не слышат ничего. Включите звук под нужным окном".to_owned()
        } else {
            format!("Зрители слышат: {names}")
        };
        let mut items = vec![note(heard)];
        let shown = |app: &App| self.sources.iter().any(|s| matches!(&s.kind, Kind::Window(Some(id)) if *id == app.id));
        let others = self.apps.iter().filter(|a| !shown(a)).map(|a| {
            let fader = self.fader(&format!("app:{}", a.id), &Listen::App(a.id.clone()), &a.name);
            column([text(&a.name).cut().width(CARD.0).text_size(12.0), fader]).gap(0.0)
        });
        let others: Vec<_> = others.collect();
        if !others.is_empty() {
            items.push(note("Программы без открытых окон:"));
            items.push(wrap(others).gap(24.0).max_height(120.0).scroll());
        }
        items.extend(self.failed[1].iter().map(|e| note(format!("Программы не найдены: {e}"))));
        section("Звук", items)
    }

    fn source(&self, source: &Source) -> View {
        let (width, height) = CARD;
        let picture = match &source.picture {
            Some(picture) => image(picture.clone()),
            None => {
                let symbol = if source.kind == Kind::Screen { "monitor" } else { "app-window" };
                row([icon(symbol).text_size(32.0).color(Color::Faint)]).justify(Align::Center)
            }
        };
        let picture = picture.width(width).height(height).background(Color::Ground).radius(4.0);
        let chosen = self.source.as_ref() == Some(&source.id);
        let title = text(&source.title).cut().width(width).text_size(12.0);
        let title = if chosen { title.color(Color::Moon) } else { title };
        let what = column([picture, title]).gap(6.0).padding(6.0).radius(6.0);
        let what = what.id(format!("source:{}", source.id)).tooltip(&source.title);
        // Beside what chooses the source, as it is a choice of its own.
        let sound = self
            .sound_of(source)
            .map(|(sound, name)| row([self.fader(&format!("of:{}", source.id), &sound, name)]).paddings(6.0, 0.0));
        let card = column(std::iter::once(what).chain(sound)).gap(0.0).padding(2.0).radius(8.0);
        card.border(if chosen { Color::Moon } else { Color::Line })
    }

    fn view(&self) -> Vec<View> {
        let look = wrap([button("look", "Обновить список").small()]);
        let what = "Экран или окно";
        let what = match &self.failed[0] {
            Some(e) => section(what, [note(format!("Нет доступа к захвату экрана: {e}")), look]),
            None if self.sources.is_empty() => section(what, [note("Показать нечего"), look]),
            None => {
                let sources = wrap(self.sources.iter().map(|s| self.source(s))).gap(12.0);
                section(what, [sources.grow().scroll(), look]).grow().min_height(340.0)
            }
        };
        let sizes = self.offer.sizes.iter().enumerate();
        let rates = self.offer.rates.iter().enumerate();
        let quality = wrap([
            wrap(sizes.map(|(i, (name, _))| choice(format!("size:{i}"), *name, i == self.size))),
            wrap(rates.map(|(i, r)| choice(format!("rate:{i}"), format!("{r} к/с"), i == self.rate))),
        ])
        .gap(24.0);
        let adaptive = param(&ADAPTIVE, f32::from(self.adaptive))
            .tooltip("Когда вам или зрителю не хватает скорости интернета, качество снижается. Если выключить, слабые зрители получат только звук");
        let mut view = vec![what, self.sound(), section("Качество", [quality, adaptive])];
        if !self.options.is_empty() {
            let options = self.offer.options.iter().zip(&self.options).map(|(p, value)| param(p, *value));
            view.push(section("Дополнительно", options));
        }
        view
    }

    fn input(&mut self, id: &str, input: Input) {
        let index = |i: &str, len| i.parse().ok().filter(|i| *i < len);
        match id.split_once(':').unwrap_or((id, "")) {
            ("look", _) => self.look(),
            ("source", id) => self.source = Some(id.to_owned()),
            ("volume", place) => {
                // What is muted keeps its volume.
                if let (Some(sound), Input::Value(volume)) = (self.sound_at(place), input)
                    && let Some(level) = self.levels.get_mut(&sound).filter(|l| l.heard)
                {
                    level.volume = volume.round().clamp(0.0, FULL as f32) as u32;
                }
            }
            ("mute", place) => {
                if let Some(sound) = self.sound_at(place) {
                    self.toggle(sound);
                }
            }
            (id, _) if id == ADAPTIVE.id => {
                if let Input::Value(value) = input {
                    self.adaptive = value != 0.0;
                }
            }
            ("size", i) => self.size = index(i, self.offer.sizes.len()).unwrap_or(self.size),
            ("rate", i) => self.rate = index(i, self.offer.rates.len()).unwrap_or(self.rate),
            _ => {
                let option = self.offer.options.iter().position(|p| p.id == id);
                if let (Some(i), Input::Value(value)) = (option, input) {
                    self.options[i] = self.offer.options[i].repair(Some(value));
                }
            }
        }
    }

    fn request(&self) -> Option<Request> {
        let (_, (max_width, max_height)) = *self.offer.sizes.get(self.size)?;
        Some(Request {
            source: self.source.clone()?,
            max_width,
            max_height,
            fps: *self.offer.rates.get(self.rate)?,
            adaptive: self.adaptive,
            options: self.options().collect(),
        })
    }

    fn options(&self) -> impl Iterator<Item = (String, String)> {
        self.offer.options.iter().zip(&self.options).map(|(p, value)| (p.id.to_owned(), value.to_string()))
    }

    fn sounds(&self) -> Sounds {
        self.levels
            .iter()
            .filter(|(_, l)| l.heard && l.volume > 0)
            .map(|(sound, l)| (sound.clone(), l.volume))
            .collect()
    }

    fn values(&self) -> Values {
        let state = |l: &Level| format!("{} {}", if l.heard { "on" } else { "off" }, l.volume);
        let everything = self.levels.get(&Listen::Everything).map(|l| ("everything", state(l)));
        let apps: Vec<_> = self
            .levels
            .iter()
            .filter_map(|(sound, level)| match sound {
                Listen::App(id) => Some(format!("{} {id}", state(level))),
                Listen::Everything => None,
            })
            .collect();
        let apps = (!apps.is_empty()).then(|| ("apps", apps.join("\n")));
        let size = self.offer.sizes.get(self.size).map(|(name, _)| ("size", (*name).to_owned()));
        let rate = self.offer.rates.get(self.rate).map(|r| ("rate", r.to_string()));
        let adaptive = Some((ADAPTIVE.id, if self.adaptive { "on" } else { "off" }.to_owned()));
        [everything, apps, size, rate, adaptive]
            .into_iter()
            .flatten()
            .map(|(name, value)| (name.to_owned(), value))
            .chain(self.options())
            .collect()
    }
}

/// Fills in what sources look like, by their places in the list, as it arrives. Does
/// not wait for long: a program may hang.
pub fn add_pictures(sources: &mut [Source], pictures: &Receiver<(usize, Image)>) {
    const PATIENCE: Duration = Duration::from_secs(2);
    let end = Instant::now() + PATIENCE;
    while let Ok((i, picture)) = pictures.recv_timeout(end.saturating_duration_since(Instant::now())) {
        if let Some(source) = sources.get_mut(i) {
            source.picture = Some(picture);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use sleep_plugin::Action;
    use sleep_plugin::ui::{self, What};

    use super::*;
    use crate::testing::{Desk, until};

    static CLOSED: AtomicBool = AtomicBool::new(false);

    /// What was asked for, in order.
    static STARTED: Mutex<Vec<Request>> = Mutex::new(vec![]);

    const OPEN: Offer = Offer {
        codec: Codec::H264,
        start: |request, sink| {
            STARTED.lock().unwrap().push(request);
            sink.packet(0, &[1]);
            Ok(Box::new(sink))
        },
        sources: || {
            let source = |id: &str, kind| Source { id: id.into(), title: id.into(), kind, picture: None };
            Ok(vec![
                source("display:1", Kind::Screen),
                source("window:1", Kind::Window(Some("a".into()))),
                source("window:2", Kind::Window(Some("helper".into()))),
                source("window:3", Kind::Window(Some("a".into()))),
            ])
        },
        sound: Some(Sound {
            apps: || Ok(["a", "b"].map(|a| App { id: a.into(), name: a.into() }).into()),
            within: |_| vec![],
            start: |_, _| Err("не сейчас".into()),
        }),
        sizes: SIZES,
        rates: RATES,
        options: &[Param { id: "cursor", name: "", initial: 1.0, control: Control::Switch }],
    };

    /// Everything is closed once the flag is set.
    const OFFER: Offer =
        Offer { sources: || if CLOSED.load(Ordering::Relaxed) { Ok(vec![]) } else { (OPEN.sources)() }, ..OPEN };

    fn click(panel: &mut Basics, ids: &[&str]) {
        ids.iter().for_each(|id| panel.input(id, Input::Click));
    }

    fn set(panel: &mut Basics, id: &str, volume: f32) {
        panel.input(id, Input::Value(volume));
    }

    fn app(id: &str) -> Listen {
        Listen::App(id.into())
    }

    #[test]
    fn choices_become_a_request_and_are_remembered() {
        let mut panel = Basics::open(OFFER, &Values::new(), None);
        assert_eq!(panel.request(), None);
        click(&mut panel, &["source:window:1", "size:9", "nonsense"]);
        let request = panel.request().unwrap();
        assert_eq!((request.max_height, request.fps, panel.sounds()), (1080, 60, Sounds::new()));

        click(&mut panel, &["size:1", "rate:0", "mute:app:a", "mute:app:gone"]);
        set(&mut panel, "volume:app:a", 70.0);
        set(&mut panel, "volume:app:gone", 20.0);
        let request = panel.request().unwrap();
        assert_eq!((request.source.as_str(), request.max_height, request.fps), ("window:1", 1440, 30));
        assert_eq!(panel.sounds(), Sounds::from([(app("a"), 70), (app("gone"), 20)]));

        // The next one has everything but the source, and only programs that run.
        let next = Basics::open(OFFER, &panel.values(), None);
        assert_eq!((next.size, next.rate, &next.source), (1, 0, &None));
        assert_eq!(next.sounds(), Sounds::from([(app("a"), 70)]));
        click(&mut panel, &["mute:of:display:1"]);
        set(&mut panel, "volume:of:display:1", 35.0);
        assert_eq!(Basics::open(OFFER, &panel.values(), None).sounds(), Sounds::from([(Listen::Everything, 35)]));
        // Also how loud a program was before it was muted.
        assert_eq!(Basics::open(OFFER, &panel.values(), None).level(&app("a")).volume, 70);

        assert!(request.adaptive);
        set(&mut panel, "adaptive", 0.0);
        assert!(!panel.request().unwrap().adaptive);
        assert!(!Basics::open(OFFER, &panel.values(), None).adaptive);

        // Shown already: it may be on another desktop, and has a quality of its own.
        let shown = Request { source: "window:7".into(), max_width: 3840, max_height: 2160, ..request };
        assert_eq!(Basics::open(OFFER, &panel.values(), Some(&shown)).request(), Some(shown));

        // A window that has been closed in the meantime.
        CLOSED.store(true, Ordering::Relaxed);
        click(&mut panel, &["look"]);
        assert_eq!(panel.request(), None);
    }

    #[test]
    fn the_page_starts_and_changes_what_is_shown() {
        let data = std::env::temp_dir().join(format!("sleep-share-{}", std::process::id()));
        let desk = Desk::new(data.clone());
        let mut page = SharePage::new(OPEN, desk.client.clone());
        // It does not look for windows before it is open.
        assert_eq!(page.view().len(), 1);
        page.input("open", Input::Click);
        assert!(matches!(desk.next(), Action::Ui(ui::Action::Open(page)) if page == PAGE));
        page.input("source:window:1", Input::Click);
        let opened = |state: &mut sleep_plugin::state::State| state.page = Some(PAGE.into());
        desk.show(opened);
        let enabled = |parts: &[Part]| {
            let mut enabled = None;
            parts[1].view.walk(&mut |v| {
                if let (Some("start"), What::Button { enabled: yes, .. }) = (v.id.as_deref(), &v.what) {
                    enabled = Some(*yes);
                }
            });
            enabled.unwrap()
        };
        assert!(!enabled(&page.view()));
        page.input("start", Input::Click);
        for id in ["source:window:1", "mute:app:a", "mute:app:b"] {
            page.input(id, Input::Click);
        }
        page.input("cursor", Input::Value(0.0));
        assert!(enabled(&page.view()) && desk.wants_nothing() && page.showing.is_none());
        page.input("start", Input::Click);
        assert!(desk.closes_the_page());
        let feed = desk.feed();
        // The sound has no permission; the picture goes on.
        assert!([desk.notice(), desk.notice()].iter().all(|n| n.contains("не сейчас")));
        let asked = |n: usize| {
            until(|| STARTED.lock().unwrap().len() >= n);
            STARTED.lock().unwrap()[n - 1].clone()
        };
        let request = asked(1);
        assert_eq!((request.source.as_str(), request.max_height), ("window:1", 1080));
        assert_eq!(option(&request.options, &OPEN.options[0]), 0.0);

        // Open again: the quality changes at once.
        desk.show(|_| {});
        page.view();
        desk.show(opened);
        assert!(!enabled(&page.view()));
        page.input("size:1", Input::Click);
        let better = asked(2);
        assert_eq!((better.source.as_str(), better.max_height), ("window:1", 1440));
        until(|| page.showing.as_ref().unwrap().shown() == better);
        // Another window waits for the button.
        page.input("source:window:2", Input::Click);
        page.input("mute:app:b", Input::Click);
        assert!(enabled(&page.view()));
        assert_eq!(STARTED.lock().unwrap().len(), 2);
        page.input("start", Input::Click);
        assert_eq!(asked(3).source, "window:2");
        assert!(desk.closes_the_page());
        page.input("stop", Input::Click);
        assert!(desk.ends(&feed) && desk.closes_the_page());

        // The user leaves, or goes to another room.
        for room in [None, Some(9)] {
            desk.show(opened);
            page.view();
            page.input("source:window:1", Input::Click);
            page.input("start", Input::Click);
            assert!(desk.closes_the_page());
            let feed = desk.feed();
            desk.show(|state| state.room = room);
            page.view();
            assert!(page.showing.is_none());
            until(|| match desk.next() {
                Action::Stream(sleep_plugin::stream::Action::End(id)) => id == feed.id(),
                _ => false,
            });
        }
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn every_sound_has_a_volume() {
        let mut panel = Basics::open(OPEN, &Values::new(), None);
        let (mut faders, mut shared) = (vec![], 0);
        let view = column(panel.view());
        view.walk(&mut |v| {
            faders.extend(v.id.as_deref().filter(|id| id.starts_with("volume:")));
            shared += usize::from(v.tooltip.as_deref() == Some("Звук общий для всех окон a"));
        });
        // `a` has two windows and `b` none. Nothing is known about the sound of the other.
        assert_eq!(faders, ["volume:of:display:1", "volume:of:window:1", "volume:of:window:3", "volume:app:b"]);
        assert_eq!(shared, 2);

        click(&mut panel, &["mute:app:a", "mute:app:b"]);
        set(&mut panel, "volume:of:window:3", 40.0);
        assert_eq!(panel.sounds(), Sounds::from([(app("a"), 40), (app("b"), 100)]));
        // Muted, it stays where it is, and comes back as loud.
        click(&mut panel, &["mute:app:a"]);
        set(&mut panel, "volume:app:a", 90.0);
        assert_eq!((panel.sounds(), panel.level(&app("a")).volume), (Sounds::from([(app("b"), 100)]), 40));
        click(&mut panel, &["mute:app:a"]);
        assert_eq!(panel.sounds(), Sounds::from([(app("a"), 40), (app("b"), 100)]));
        // Everything has the programs in it.
        click(&mut panel, &["mute:of:display:1"]);
        assert_eq!(panel.sounds(), Sounds::from([(Listen::Everything, 100)]));
        click(&mut panel, &["mute:app:a"]);
        assert_eq!(panel.sounds(), Sounds::from([(app("a"), 40)]));
        set(&mut panel, "volume:app:a", 0.0);
        assert!(panel.sounds().is_empty());
    }

    #[test]
    fn pictures_find_their_sources() {
        let mut sources = (OPEN.sources)().unwrap();
        let (tx, pictures) = std::sync::mpsc::channel();
        let picture = Image::Pixels { width: 1, height: 1, data: [0; 4].into() };
        tx.send((1, picture.clone())).unwrap();
        tx.send((9, picture.clone())).unwrap();
        drop(tx);
        add_pictures(&mut sources, &pictures);
        assert_eq!(sources.into_iter().map(|s| s.picture).collect::<Vec<_>>(), [None, Some(picture), None, None]);
    }
}
