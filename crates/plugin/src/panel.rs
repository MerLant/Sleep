//! What the user sets before their screen is shown. The plugin says what there is
//! to see, and what is chosen; the client draws it, with a button to start.
//!
//! [`Basics`] is what most plugins need: the source, the sound, the size and the
//! frame rate. A plugin with more to offer keeps one and adds sections of its own.

use std::collections::BTreeMap;

use crate::Control;
use crate::sound::{App, Listen, Sound};
use crate::video::{Request, Source};

/// What a plugin wants to remember, by names of its own.
pub type Values = BTreeMap<String, String>;

#[derive(Debug, Clone, PartialEq)]
pub struct Section {
    pub title: String,
    pub items: Vec<Item>,
}

/// The `id` of whatever can be clicked comes back with the [`Input`].
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Text(String),
    /// Side by side. Which of them exclude each other is up to the plugin.
    Options(Vec<Choice>),
    /// One below the other: for many, or for long names.
    List(Vec<Choice>),
    /// A switch or a number.
    Param {
        id: String,
        name: String,
        value: f32,
        control: Control,
    },
    Button {
        id: String,
        label: String,
        enabled: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub chosen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    /// A choice or a button was clicked.
    Click,
    /// A param was changed.
    Value(f32),
}

/// Lives while the user looks at it, on a thread of its own: everything here may be
/// slow. All of it is asked anew after every input.
pub trait Panel: Send {
    fn view(&self) -> Vec<Section>;
    fn input(&mut self, id: &str, input: Input);
    /// What would be shown now. `None` while something is missing.
    fn request(&self) -> Option<Request>;
    /// Kept in the settings, and handed to the next panel.
    fn values(&self) -> Values;
}

/// What a plugin has for [`Basics`].
#[derive(Clone, Copy)]
pub struct Offer {
    /// Everything that can be shown, screens first. May be slow and may ask the user
    /// for permission.
    pub sources: fn() -> Result<Vec<Source>, String>,
    /// The same as the plugin exports.
    pub sound: Option<Sound>,
    /// Names with the largest width and height. At first, the first one is chosen.
    pub sizes: &'static [(&'static str, (u32, u32))],
    /// Frames per second. At first, the last one is chosen.
    pub rates: &'static [u32],
}

pub const SIZES: &[(&str, (u32, u32))] = &[("1080p", (1920, 1080)), ("1440p", (2560, 1440)), ("4K", (3840, 2160))];
pub const RATES: &[u32] = &[30, 60];

pub struct Basics {
    offer: Offer,
    sources: Vec<Source>,
    apps: Vec<App>,
    /// Why there are no sources or no programs.
    failed: [Option<String>; 2],
    source: Option<String>,
    listen: Option<Listen>,
    size: usize,
    rate: usize,
}

impl Basics {
    pub fn open(offer: Offer, values: &Values) -> Self {
        let value = |name: &str| values.get(name).map(String::as_str);
        let size = offer.sizes.iter().position(|(name, _)| value("size") == Some(name));
        let rate = offer.rates.iter().position(|r| value("rate") == Some(&r.to_string()));
        let apps = value("apps").map(|a| Listen::Apps(a.lines().map(str::to_owned).collect()));
        let mut basics = Self {
            offer,
            sources: vec![],
            apps: vec![],
            failed: [None, None],
            source: None,
            listen: apps.or((value("sound") == Some("all")).then_some(Listen::Everything)),
            size: size.unwrap_or(0),
            rate: rate.unwrap_or(offer.rates.len().saturating_sub(1)),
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
        let sources = &self.sources;
        self.source = self.source.take().filter(|id| sources.iter().any(|s| s.id == *id));
        let Some(sound) = self.offer.sound else { return self.listen = None };
        match (sound.apps)() {
            Ok(apps) => self.apps = apps,
            Err(e) => return (self.apps, self.failed[1]) = (vec![], Some(e)),
        }
        if let Some(Listen::Apps(ids)) = &mut self.listen {
            ids.retain(|id| self.apps.iter().any(|a| a.id == *id));
            if ids.is_empty() {
                self.listen = None;
            }
        }
    }

    /// Adds a program to those that will be heard, or takes it away.
    fn toggle(&mut self, app: &str) {
        let mut ids = match self.listen.take() {
            Some(Listen::Apps(ids)) => ids,
            _ => vec![],
        };
        match ids.iter().position(|id| id == app) {
            Some(i) => drop(ids.remove(i)),
            None => ids.push(app.to_owned()),
        }
        self.listen = (!ids.is_empty()).then_some(Listen::Apps(ids));
    }

    fn sound(&self) -> Section {
        let mut items = vec![];
        if self.offer.sound.is_some() {
            let everything = self.listen == Some(Listen::Everything);
            items.push(Item::Options(vec![
                choice("sound:none", "Без звука", self.listen.is_none()),
                choice("sound:all", "Весь компьютер, кроме Sleep", everything),
            ]));
            if !self.apps.is_empty() {
                let on = |id| matches!(&self.listen, Some(Listen::Apps(ids)) if ids.contains(id));
                let apps = self.apps.iter().map(|a| choice(format!("app:{}", a.id), &a.name, on(&a.id)));
                items.push(Item::Text("Или одна или несколько программ:".into()));
                items.push(Item::Options(apps.collect()));
            }
            items.extend(self.failed[1].iter().map(|e| Item::Text(format!("Программы не найдены: {e}"))));
        } else {
            items.push(Item::Text("Этот плагин не умеет передавать звук".into()));
        }
        Section { title: "Звук".into(), items }
    }
}

fn choice(id: impl Into<String>, label: &str, chosen: bool) -> Choice {
    Choice { id: id.into(), label: label.into(), chosen }
}

impl Panel for Basics {
    fn view(&self) -> Vec<Section> {
        let is_chosen = |s: &Source| self.source.as_ref() == Some(&s.id);
        let sources = self.sources.iter().map(|s| choice(format!("source:{}", s.id), &s.title, is_chosen(s)));
        let mut what = vec![match &self.failed[0] {
            Some(e) => Item::Text(format!("Нет доступа к захвату экрана: {e}")),
            None if self.sources.is_empty() => Item::Text("Показать нечего".into()),
            None => Item::List(sources.collect()),
        }];
        what.push(Item::Button { id: "look".into(), label: "Обновить список".into(), enabled: true });
        let sizes = self.offer.sizes.iter().enumerate();
        let rates = self.offer.rates.iter().enumerate();
        let quality = vec![
            Item::Options(sizes.map(|(i, (name, _))| choice(format!("size:{i}"), name, i == self.size)).collect()),
            Item::Options(
                rates.map(|(i, r)| choice(format!("rate:{i}"), &format!("{r} к/с"), i == self.rate)).collect(),
            ),
        ];
        vec![
            Section { title: "Экран или окно".into(), items: what },
            self.sound(),
            Section { title: "Качество".into(), items: quality },
        ]
    }

    fn input(&mut self, id: &str, _: Input) {
        let index = |i: &str, len| i.parse().ok().filter(|i| *i < len);
        match id.split_once(':').unwrap_or((id, "")) {
            ("look", _) => self.look(),
            ("source", id) => self.source = Some(id.to_owned()),
            ("sound", "all") => self.listen = Some(Listen::Everything),
            ("sound", _) => self.listen = None,
            ("app", id) => self.toggle(id),
            ("size", i) => self.size = index(i, self.offer.sizes.len()).unwrap_or(self.size),
            ("rate", i) => self.rate = index(i, self.offer.rates.len()).unwrap_or(self.rate),
            _ => {}
        }
    }

    fn request(&self) -> Option<Request> {
        let (_, (max_width, max_height)) = *self.offer.sizes.get(self.size)?;
        Some(Request {
            source: self.source.clone()?,
            max_width,
            max_height,
            fps: *self.offer.rates.get(self.rate)?,
            listen: self.listen.clone(),
            options: Values::new(),
        })
    }

    fn values(&self) -> Values {
        let sound = match &self.listen {
            None => None,
            Some(Listen::Everything) => Some(("sound", "all".to_owned())),
            Some(Listen::Apps(ids)) => Some(("apps", ids.join("\n"))),
        };
        let size = self.offer.sizes.get(self.size).map(|(name, _)| ("size", (*name).to_owned()));
        let rate = self.offer.rates.get(self.rate).map(|r| ("rate", r.to_string()));
        [sound, size, rate].into_iter().flatten().map(|(name, value)| (name.to_owned(), value)).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    static CLOSED: AtomicBool = AtomicBool::new(false);

    const OFFER: Offer = Offer {
        sources: || {
            if CLOSED.load(Ordering::Relaxed) {
                return Ok(vec![]);
            }
            Ok(vec![Source { id: "window:1".into(), title: "Окно".into() }])
        },
        sound: Some(Sound {
            apps: || Ok(["a", "b"].map(|a| App { id: a.into(), name: a.into() }).into()),
            start: |_, _| Err("не сейчас".into()),
        }),
        sizes: SIZES,
        rates: RATES,
    };

    fn click(panel: &mut Basics, ids: &[&str]) {
        ids.iter().for_each(|id| panel.input(id, Input::Click));
    }

    #[test]
    fn choices_become_a_request_and_are_remembered() {
        let mut panel = Basics::open(OFFER, &Values::new());
        assert_eq!(panel.request(), None);
        click(&mut panel, &["source:window:1", "size:9", "nonsense"]);
        let request = panel.request().unwrap();
        assert_eq!((request.max_height, request.fps, request.listen), (1080, 60, None));

        click(&mut panel, &["size:1", "rate:0", "sound:all", "app:a", "app:gone", "app:b", "app:b"]);
        let request = panel.request().unwrap();
        assert_eq!((request.source.as_str(), request.max_height, request.fps), ("window:1", 1440, 30));
        assert_eq!(request.listen, Some(Listen::Apps(vec!["a".into(), "gone".into()])));

        // The next one has everything but the source, and only programs that run.
        let next = Basics::open(OFFER, &panel.values());
        assert_eq!((next.size, next.rate, &next.source), (1, 0, &None));
        assert_eq!(next.listen, Some(Listen::Apps(vec!["a".into()])));
        click(&mut panel, &["sound:all"]);
        assert_eq!(Basics::open(OFFER, &panel.values()).listen, Some(Listen::Everything));

        // A window that has been closed in the meantime.
        CLOSED.store(true, Ordering::Relaxed);
        click(&mut panel, &["look"]);
        assert_eq!(panel.request(), None);
    }
}
