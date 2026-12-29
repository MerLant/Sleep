//! Runs what plugins draw in our window: the client's side of [`sleep_plugin::ui`].

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use sleep_plugin::events::Listener;
use sleep_plugin::loader::{InUse, Plugin, loaded};
use sleep_plugin::ui::{Action, App, Client, Input, Open, Part, Place, Region, Setup, Side, View};

use crate::plugins;

/// Animations are drawn this often at most.
const FRAME: Duration = Duration::from_millis(16);

pub enum UiEvent {
    /// Everything it shows from now on.
    Shown(Vec<Part>),
    Action(Action),
    /// It has stopped.
    Failed(String),
}

enum Message {
    App(App),
    Input(String, Input),
    Redraw,
    /// What was shown last is on the screen.
    Drawn,
    Close,
}

/// Plugins of these folders that draw something, in the same order.
pub fn drawing(folders: &[String]) -> Vec<(&'static Plugin, Open)> {
    loaded(folders).into_iter().filter_map(|p| Some((p, p.exports.ui?))).collect()
}

/// The UI of one plugin, on a thread of its own. Dropping it silences the plugin at
/// once, without waiting for it.
pub struct Host {
    inbox: Sender<Message>,
    _events: Listener<UiEvent>,
    /// What the plugin has been told, so that it is not told twice.
    told: Option<App>,
    parts: Vec<Shown>,
    /// The plugin does not know yet that they are on the screen.
    fresh: bool,
}

struct Shown {
    place: Place,
    view: Rc<View>,
}

impl Host {
    /// `on_event` runs on any thread.
    pub fn start(plugin: &'static Plugin, open: Open, on_event: impl FnMut(UiEvent) + Send + 'static) -> Self {
        let listener = Listener::new(on_event);
        let events = listener.events();
        let (inbox, messages) = channel();
        let redraw = inbox.clone();
        let work = move || {
            let _in_use = InUse::new(&plugin.folder);
            let answers = events.clone();
            // Dropped with the plugin's part: whatever it still wants is ignored.
            let actions = Listener::new(move |action| match action {
                Action::Redraw => drop(redraw.send(Message::Redraw)),
                action => answers.send(UiEvent::Action(action)),
            });
            let data = match plugins::data(&plugin.folder) {
                Ok(data) => data,
                Err(e) => return events.send(UiEvent::Failed(e.to_string())),
            };
            let setup = Setup { directory: plugin.directory.clone(), data, client: Client::new(actions.events()) };
            let mut ui = match plugin.run(|| open(setup)) {
                Ok(ui) => ui,
                Err(e) => return events.send(UiEvent::Failed(e)),
            };
            let mut app = None;
            let mut shown = None;
            // An animation goes on once its last picture is on the screen, so it rests
            // while the window is hidden.
            let (mut wanted, mut waiting) = (false, false);
            'open: while let Ok(first) = messages.recv() {
                let start = Instant::now();
                let mut news = false;
                for message in std::iter::once(first).chain(messages.try_iter()) {
                    match (message, &app) {
                        (Message::App(new), _) => (app, news) = (Some(new), true),
                        (Message::Input(id, input), Some(app)) => {
                            let done = plugin.run(|| {
                                ui.input(&id, input, app);
                                Ok(())
                            });
                            if let Err(e) = done {
                                events.send(UiEvent::Failed(e));
                                break 'open;
                            }
                            news = true;
                        }
                        (Message::Close, _) => break 'open,
                        (Message::Redraw, _) => wanted = true,
                        (Message::Drawn, _) => waiting = false,
                        (Message::Input(..), None) => {}
                    }
                }
                // It begins once it knows what there is.
                let Some(app) = &app else { continue };
                if !news && (waiting || !wanted) {
                    continue;
                }
                wanted = false;
                match plugin.run(|| Ok(ui.view(app))) {
                    Ok(parts) if shown.as_ref() == Some(&parts) => {}
                    Ok(parts) => {
                        shown = Some(parts.clone());
                        waiting = true;
                        events.send(UiEvent::Shown(parts));
                    }
                    Err(e) => {
                        events.send(UiEvent::Failed(e));
                        break;
                    }
                }
                std::thread::sleep(FRAME.saturating_sub(start.elapsed()));
            }
            plugin.tell(|| drop(ui));
        };
        if let Err(e) = std::thread::Builder::new().name("plugin-ui".into()).spawn(work) {
            listener.events().send(UiEvent::Failed(e.to_string()));
        }
        Self { inbox, _events: listener, told: None, parts: vec![], fresh: false }
    }

    pub fn tell(&mut self, app: App) {
        if self.told.as_ref() != Some(&app) {
            let _ = self.inbox.send(Message::App(app.clone()));
            self.told = Some(app);
        }
    }

    pub fn input(&self, id: &str, input: Input) {
        let _ = self.inbox.send(Message::Input(id.to_owned(), input));
    }

    pub fn show(&mut self, parts: Vec<Part>) {
        self.parts = parts.into_iter().map(|p| Shown { place: p.place, view: Rc::new(p.view) }).collect();
        self.fresh = true;
    }

    /// To be called when the window is drawn.
    pub fn drawn(&mut self) {
        if std::mem::take(&mut self.fresh) {
            let _ = self.inbox.send(Message::Drawn);
        }
    }

    /// Everything that is shown, wherever.
    pub fn views(&self) -> impl Iterator<Item = &Rc<View>> {
        self.parts.iter().map(|p| &p.view)
    }

    /// The title and the content of one of its pages.
    pub fn page(&self, page: &str) -> Option<(&str, &Rc<View>)> {
        self.parts.iter().find_map(|p| match &p.place {
            Place::Page { id, title } if id == page => Some((title.as_str(), &p.view)),
            _ => None,
        })
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.inbox.send(Message::Close);
    }
}

/// Something that is drawn beside things of the client's.
#[derive(Clone)]
pub struct Beside {
    /// Folder name of the plugin.
    pub plugin: &'static str,
    /// Different for everything in one place.
    pub number: usize,
    pub side: Side,
    pub view: Rc<View>,
}

/// What all plugins show, sorted by where.
#[derive(Default)]
pub struct Parts {
    regions: HashMap<Region, Vec<Beside>>,
    /// Above the whole window.
    pub window: Vec<Beside>,
}

impl Parts {
    /// Of these plugins, in this order.
    pub fn collect<'a>(hosts: impl Iterator<Item = (&'static str, &'a Host)>) -> Self {
        let mut all = Self::default();
        for (plugin, host) in hosts {
            for (number, part) in host.parts.iter().enumerate() {
                let beside = |side| Beside { plugin, number, side, view: part.view.clone() };
                match &part.place {
                    Place::At(region, side) => all.regions.entry(region.clone()).or_default().push(beside(*side)),
                    Place::Window => all.window.push(beside(Side::Over)),
                    Place::Page { .. } => {}
                }
            }
        }
        all
    }

    pub fn at(&self, region: &Region) -> &[Beside] {
        self.regions.get(region).map_or(&[], Vec::as_slice)
    }

    /// Whether messages have the same parts as in the other one.
    pub fn same_messages(&self, other: &Self) -> bool {
        let count = |parts: &Self| parts.regions.keys().filter(|r| matches!(r, Region::Message(_))).count();
        let same = |(region, parts): (&Region, &Vec<Beside>)| {
            let others = other.at(region);
            !matches!(region, Region::Message(_))
                || (parts.len() == others.len()
                    && parts.iter().zip(others).all(|(a, b)| a.side == b.side && a.view == b.view))
        };
        count(self) == count(other) && self.regions.iter().all(same)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::mpsc;

    use sleep_plugin::export::Exports;
    use sleep_plugin::ui::{Ui, text};

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// Shows how often it has been clicked, and who we are.
    struct Counter(Client, u32);
    impl Ui for Counter {
        fn view(&mut self, app: &App) -> Vec<Part> {
            vec![
                Part::after(Region::Strip, text(format!("{:?} {}", app.me, self.1))),
                Part::page("page", "Страница", text("")),
            ]
        }
        fn input(&mut self, id: &str, _: Input, _: &App) {
            assert!(id != "bad", "expected in this test");
            self.1 += 1;
            self.0.notify("нажато");
        }
    }

    fn start(open: Open) -> (Host, impl Fn() -> Result<Vec<Part>, String>) {
        let exports = Exports { ui: Some(open), ..Exports::NONE };
        let plugin = Plugin::new(Path::new("/plugins/counter"), exports).unwrap();
        let (tx, events) = mpsc::channel();
        let host = Host::start(plugin, open, move |e| drop(tx.send(e)));
        let next = move || loop {
            match events.recv_timeout(WAIT).expect("an answer") {
                UiEvent::Shown(parts) => return Ok(parts),
                UiEvent::Failed(e) => return Err(e),
                UiEvent::Action(action) => assert!(matches!(action, Action::Notify(t) if t == "нажато")),
            }
        };
        (host, next)
    }

    #[test]
    fn a_plugin_draws_until_it_fails() {
        let (mut host, next) = start(|setup| Ok(Box::new(Counter(setup.client, 0))));
        // Before it knows anything it is not asked.
        host.input("early", Input::Click);
        host.tell(App { me: Some(7), ..App::default() });
        let label = |parts: &[Part]| parts[0].view.label().unwrap().to_owned();
        assert_eq!(label(&next().unwrap()), "Some(7) 0");
        host.input("good", Input::Click);
        let parts = next().unwrap();
        assert_eq!(label(&parts), "Some(7) 1");

        host.show(parts);
        assert_eq!(host.page("page").map(|(title, _)| title), Some("Страница"));
        let all = Parts::collect([("counter", &host)].into_iter());
        assert_eq!((all.at(&Region::Strip).len(), all.at(&Region::Settings).len()), (1, 0));

        host.input("bad", Input::Click);
        assert!(next().unwrap_err().contains("паника"));
        assert_eq!(start(|_| Err("не хочу".into())).1(), Err("не хочу".into()));
    }

    /// Shows a new number every time it is asked, as fast as it can.
    struct Animation(Client, u32);
    impl Ui for Animation {
        fn view(&mut self, _: &App) -> Vec<Part> {
            self.1 += 1;
            self.0.redraw();
            vec![Part::window(text(self.1.to_string()))]
        }
        fn input(&mut self, _: &str, _: Input, _: &App) {}
    }

    #[test]
    fn an_animation_rests_while_nobody_sees_it() {
        let exports = Exports { ui: Some(|setup| Ok(Box::new(Animation(setup.client, 0)))), ..Exports::NONE };
        let plugin = Plugin::new(Path::new("/plugins/animation"), exports).unwrap();
        let (tx, events) = mpsc::channel();
        let mut host = Host::start(plugin, exports.ui.unwrap(), move |e| drop(tx.send(e)));
        host.tell(App::default());
        for expected in ["1", "2", "3"] {
            let Ok(UiEvent::Shown(parts)) = events.recv_timeout(WAIT) else { panic!("no picture") };
            assert_eq!(parts[0].view.label(), Some(expected));
            assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
            host.show(parts);
            host.drawn();
        }
    }

    #[test]
    fn only_messages_that_changed_are_measured_anew() {
        let parts = |texts: &[(i64, &str)]| {
            let shown = texts.iter().map(|(id, t)| Beside {
                plugin: "one",
                number: *id as usize,
                side: Side::After,
                view: Rc::new(text(*t)),
            });
            let regions = texts.iter().zip(shown).map(|((id, _), b)| (Region::Message(*id), vec![b])).collect();
            Parts { regions, window: vec![] }
        };
        assert!(parts(&[(1, "a")]).same_messages(&parts(&[(1, "a")])));
        for other in [&[(1, "b")][..], &[(2, "a")], &[], &[(1, "a"), (2, "a")]] {
            assert!(!parts(&[(1, "a")]).same_messages(&parts(other)));
        }
    }
}
