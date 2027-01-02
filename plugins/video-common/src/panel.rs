//! The usual button and [page](PAGE) for sharing a screen: the source, the sound, the size
//! and the frame rate, and [options](Offer::options) of the plugin's own.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use sleep_plugin::i18n::Catalog;
use sleep_plugin::stream::Codec;
use sleep_plugin::ui::{
    Align, Color, Control, Image, Input, Look, Param, Part, Region, View, button, choice, column, icon, icon_button,
    image, note, param_with, row, section, slider, text, wrap,
};
use sleep_plugin::{Client, Plugin};

use crate::capture::{Kind, Request, Source, Start};
use crate::programs::{App, Listen, Sound, Sounds};
use crate::showing::Showing;

/// The id of the page.
pub const PAGE: &str = "share";

const APP_WINDOW: &str = include_str!("../assets/icons/app-window.svg");
const LINK: &str = include_str!("../assets/icons/link.svg");
const MONITOR: &str = include_str!("../assets/icons/monitor.svg");
const MONITOR_OFF: &str = include_str!("../assets/icons/monitor-off.svg");
const MONITOR_UP: &str = include_str!("../assets/icons/monitor-up.svg");
const VOLUME_X: &str = include_str!("../assets/icons/volume-x.svg");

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
    graph: sleep_audio_common::GraphClient,
    _offered: Option<sleep_plugin::ext::Provided>,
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
        let graph = sleep_audio_common::GraphClient::connect(&client);
        let offered = offer.sound.map(|s| sleep_audio_common::offer(&client, std::slice::from_ref(s.node)));
        Self { offer, client, graph, _offered: offered, file, basics: None, showing: None }
    }
}

impl Plugin for SharePage {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        let catalog = &state.catalog;
        // Never goes on in another room.
        self.showing.take_if(|s| s.is_over() || state.room != Some(s.room()));
        let (shown, open) = (self.showing.as_ref().map(Showing::shown), state.page.as_deref() == Some(PAGE));
        // It never stops anything by itself: that is on the page it opens.
        let tooltip = if shown.is_some() {
            catalog.t("video.sharing_tooltip")
        } else {
            catalog.t("video.share_screen")
        };
        let switch = icon_button("open", MONITOR_UP, tooltip).chosen(open).enabled(state.connected);
        let switch = if shown.is_some() { switch.look(Look::Danger) } else { switch };
        let mut parts = vec![Part::before(Region::Switches, switch)];
        if let Some(me) = state.me.filter(|_| state.streaming) {
            let mark = icon(MONITOR_UP).text_size(14.0).color(Color::Moon).tooltip(catalog.t("video.sharing_badge"));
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
        let label = if shown.is_some() { catalog.t("video.switch") } else { catalog.t("video.start") };
        let news = basics.request().is_some_and(|r| shown.as_ref() != Some(&r));
        let start = button("start", label).look(Look::Primary).enabled(news);
        let wired = self.offer.sound.is_none_or(|s| self.graph.node(s.node.id).is_some_and(|n| n.on));
        let hint = if !wired && !basics.sounds().is_empty() {
            Some(note(catalog.t("video.audio_unwired")).color(Color::Moon))
        } else {
            shown.is_some().then(|| note(catalog.t("video.live_hint")))
        };
        let stop = shown.is_some().then(|| {
            button("stop", catalog.t("video.stop")).with_icon(MONITOR_OFF).look(Look::Danger)
        });
        let buttons = row(stop.into_iter().chain([start])).justify(Align::End);
        let bottom = column(hint.into_iter().chain([buttons])).padding(16.0);
        let line = row([]).height(1.0).background(Color::Line);
        let all = column(basics.view(catalog)).gap(16.0).padding(16.0).grow().scroll();
        let page = column([all, line, bottom]).gap(0.0).grow();
        parts.push(Part::page(PAGE, catalog.t("video.title"), page));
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

/// Names with the largest width and height. The first is the default.
const SIZES: &[(&str, (u32, u32))] = &[("1080p", (1920, 1080)), ("1440p", (2560, 1440)), ("4K", (3840, 2160))];
/// Frames per second. The last is the default.
const RATES: &[u32] = &[30, 60];

const ADAPTIVE: Param = Param {
    id: "adaptive",
    name: "video.adaptive",
    initial: 1.0,
    control: Control::Switch,
};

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
        let size = SIZES.iter().position(|(name, size)| match shown {
            Some(shown) => *size == (shown.max_width, shown.max_height),
            None => value("size") == Some(name),
        });
        let rate = RATES.iter().position(|r| match shown {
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
            rate: rate.unwrap_or(RATES.len() - 1),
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
    fn sound_of<'a>(&'a self, source: &Source, catalog: &'a Catalog) -> Option<(Listen, &'a str)> {
        self.offer.sound?;
        match &source.kind {
            Kind::Screen => Some((Listen::Everything, catalog.t("video.computer"))),
            Kind::Window(app) => {
                let app = self.apps.iter().find(|a| Some(&a.id) == app.as_ref())?;
                Some((Listen::App(app.id.clone()), &app.name))
            }
        }
    }

    /// The sound that an element is for: `of:` and a source, or `app:` and a program.
    /// Several windows have the same sound, but each has a slider of its own.
    fn sound_at(&self, place: &str) -> Option<Listen> {
        let empty = Catalog::default();
        match place.split_once(':')? {
            ("of", id) => Some(self.sound_of(self.sources.iter().find(|s| s.id == id)?, &empty)?.0),
            ("app", id) => Some(Listen::App(id.to_owned())),
            _ => None,
        }
    }

    /// Tells that a change here is a change for others in the list.
    fn shared(&self, sound: &Listen, name: &str, catalog: &Catalog) -> Option<View> {
        let same = self.sources.iter().filter(|s| self.sound_of(s, catalog).is_some_and(|(s, _)| s == *sound));
        let text = match sound {
            Listen::Everything => catalog.t("video.shared_displays").to_owned(),
            Listen::App(_) => catalog.tf("video.shared_windows", &[("name", &name)]),
        };
        (same.count() > 1).then(|| icon(LINK).text_size(12.0).color(Color::Muted).tooltip(text))
    }

    /// How loud something is, to be changed.
    fn fader(&self, place: &str, sound: &Listen, name: &str, catalog: &Catalog) -> View {
        let Level { volume, heard } = self.level(sound);
        let (symbol, tooltip) = if heard {
            ("volume-2", catalog.tf("video.mute_audio", &[("name", &name)]))
        } else {
            (VOLUME_X, catalog.tf("video.enable_audio", &[("name", &name)]))
        };
        let switch = icon_button(format!("mute:{place}"), symbol, tooltip).small();
        let level = slider(format!("volume:{place}"), volume as f32, (0.0, FULL as f32), 5.0).enabled(heard);
        let number =
            row([note(format!("{volume} %"))]).width(40.0).justify(Align::End).opacity(if heard { 1.0 } else { 0.5 });
        let shared = self.shared(sound, name, catalog);
        row([switch].into_iter().chain(shared).chain([level.grow(), number])).width(CARD.0).height(28.0)
    }

    /// What will be heard, and the programs that have no window to choose.
    fn sound(&self, catalog: &Catalog) -> View {
        let title = catalog.t("video.audio_section");
        if self.offer.sound.is_none() {
            return section(title, [note(catalog.t("video.audio_unsupported"))]);
        }
        let names = self.apps.iter().filter(|a| self.level(&Listen::App(a.id.clone())).heard).map(|a| a.name.as_str());
        let names = names.collect::<Vec<_>>().join(", ");
        let heard = if self.level(&Listen::Everything).heard {
            catalog.t("video.hear_all").to_owned()
        } else if names.is_empty() {
            catalog.t("video.hear_none").to_owned()
        } else {
            catalog.tf("video.hear_apps", &[("names", &names)])
        };
        let mut items = vec![note(heard)];
        let shown = |app: &App| self.sources.iter().any(|s| matches!(&s.kind, Kind::Window(Some(id)) if *id == app.id));
        let others = self.apps.iter().filter(|a| !shown(a)).map(|a| {
            let fader = self.fader(&format!("app:{}", a.id), &Listen::App(a.id.clone()), &a.name, catalog);
            column([text(&a.name).cut().width(CARD.0).text_size(12.0), fader]).gap(0.0)
        });
        let others: Vec<_> = others.collect();
        if !others.is_empty() {
            items.push(note(catalog.t("video.background_apps")));
            items.push(wrap(others).gap(24.0).max_height(120.0).scroll());
        }
        items.extend(self.failed[1].iter().map(|e| note(catalog.tf("video.apps_not_found", &[("error", e)]))));
        section(title, items)
    }

    fn source(&self, source: &Source, catalog: &Catalog) -> View {
        let (width, height) = CARD;
        let picture = match &source.picture {
            Some(picture) => image(picture.clone()),
            None => {
                let symbol = if source.kind == Kind::Screen { MONITOR } else { APP_WINDOW };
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
            .sound_of(source, catalog)
            .map(|(sound, name)| row([self.fader(&format!("of:{}", source.id), &sound, name, catalog)]).paddings(6.0, 0.0));
        let card = column(std::iter::once(what).chain(sound)).gap(0.0).padding(2.0).radius(8.0);
        card.border(if chosen { Color::Moon } else { Color::Line })
    }

    fn view(&self, catalog: &Catalog) -> Vec<View> {
        let look = wrap([button("look", catalog.t("video.refresh")).small()]);
        let what = catalog.t("video.source_section");
        let what = match &self.failed[0] {
            Some(e) => section(what, [note(catalog.tf("video.no_permission", &[("error", e)])), look]),
            None if self.sources.is_empty() => section(what, [note(catalog.t("video.nothing_to_share")), look]),
            None => {
                let sources = wrap(self.sources.iter().map(|s| self.source(s, catalog))).gap(12.0);
                section(what, [sources.grow().scroll(), look]).grow().min_height(340.0)
            }
        };
        let sizes = SIZES.iter().enumerate();
        let rates = RATES.iter().enumerate();
        let fps_unit = catalog.t("video.fps");
        let quality = wrap([
            wrap(sizes.map(|(i, (name, _))| choice(format!("size:{i}"), *name, i == self.size))),
            wrap(rates.map(|(i, r)| choice(format!("rate:{i}"), format!("{r} {fps_unit}"), i == self.rate))),
        ])
        .gap(24.0);
        let adaptive = param_with(&ADAPTIVE, f32::from(self.adaptive), catalog).tooltip(catalog.t("video.adaptive_hint"));
        let mut view = vec![what, self.sound(catalog), section(catalog.t("video.quality"), [quality, adaptive])];
        if !self.options.is_empty() {
            let options = self.offer.options.iter().zip(&self.options).map(|(p, value)| param_with(p, *value, catalog));
            view.push(section(catalog.t("video.more"), options));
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
            ("size", i) => self.size = index(i, SIZES.len()).unwrap_or(self.size),
            ("rate", i) => self.rate = index(i, RATES.len()).unwrap_or(self.rate),
            _ => {
                let option = self.offer.options.iter().position(|p| p.id == id);
                if let (Some(i), Input::Value(value)) = (option, input) {
                    self.options[i] = self.offer.options[i].repair(Some(value));
                }
            }
        }
    }

    fn request(&self) -> Option<Request> {
        let (_, (max_width, max_height)) = *SIZES.get(self.size)?;
        Some(Request {
            source: self.source.clone()?,
            max_width,
            max_height,
            fps: *RATES.get(self.rate)?,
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
        let size = SIZES.get(self.size).map(|(name, _)| ("size", (*name).to_owned()));
        let rate = RATES.get(self.rate).map(|r| ("rate", r.to_string()));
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
