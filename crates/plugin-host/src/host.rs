//! Runs a plugin while it is switched on: tells it what there is, and passes on what it
//! draws and wants.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use sleep_plugin::events::Listener;
use sleep_plugin::state::State;
use sleep_plugin::ui::{self, Input, Part, Place, Region, Side, View};
use sleep_plugin::{Action, Client};

use crate::loader::{Owned, Plugin};

/// Animations are drawn this often at most.
const FRAME: Duration = Duration::from_millis(16);

pub enum Event {
    /// Everything it shows from now on.
    Shown(Vec<Part>),
    Action(Action),
    /// It has stopped.
    Failed(String),
}

enum Message {
    State(Arc<State>),
    Input(String, Input),
    Redraw,
    /// What was shown last is on the screen.
    Drawn,
    Close,
}

/// One plugin, on a thread of its own. Dropping it silences the plugin at
/// once, without waiting for it.
pub struct Host {
    inbox: Sender<Message>,
    _events: Listener<Event>,
    /// What the plugin has been told, so that it is not told twice.
    told: Option<Arc<State>>,
    parts: Vec<Shown>,
    /// The plugin does not know yet that they are on the screen.
    fresh: bool,
}

struct Shown {
    place: Place,
    view: Arc<View>,
}

impl Host {
    /// `data` is where the plugin keeps files of its own. `on_event` runs on any thread.
    pub fn start(plugin: &'static Plugin, data: PathBuf, on_event: impl FnMut(Event) + Send + 'static) -> Self {
        let listener = Listener::new(on_event);
        let events = listener.events();
        let (inbox, messages) = channel();
        let redraw = inbox.clone();
        let work = move || {
            let answers = events.clone();
            // Dropped with the plugin's part: whatever it still wants is ignored.
            let actions = Listener::new(move |action| match action {
                Action::Ui(ui::Action::Redraw) => drop(redraw.send(Message::Redraw)),
                action => answers.send(Event::Action(action)),
            });
            let client = Client::new(actions.events(), plugin.directory.clone(), data);
            let own = client.clone();
            let mut running = match Owned::new(plugin, || (plugin.exports.open)(own)) {
                Ok(running) => running,
                Err(e) => return events.send(Event::Failed(e)),
            };
            let mut knows = false;
            let mut shown = None;
            // An animation goes on once its last picture is on the screen, so it rests
            // while the window is hidden.
            let (mut wanted, mut waiting) = (false, false);
            'open: while let Ok(first) = messages.recv() {
                let start = Instant::now();
                let mut news = false;
                for message in std::iter::once(first).chain(messages.try_iter()) {
                    match (message, knows) {
                        (Message::State(state), _) => {
                            client.set_state(state);
                            (knows, news) = (true, true);
                        }
                        (Message::Input(id, input), true) => {
                            let done = running.run(|plugin| {
                                plugin.input(&id, input);
                                Ok(())
                            });
                            if let Err(e) = done {
                                events.send(Event::Failed(e));
                                break 'open;
                            }
                            news = true;
                        }
                        (Message::Close, _) => break 'open,
                        (Message::Redraw, _) => wanted = true,
                        (Message::Drawn, _) => waiting = false,
                        (Message::Input(..), false) => {}
                    }
                }
                // It begins once it knows what there is.
                if !knows || (!news && (waiting || !wanted)) {
                    continue;
                }
                wanted = false;
                match running.run(|plugin| Ok(plugin.view())) {
                    Ok(parts) if shown.as_ref() == Some(&parts) => {}
                    Ok(parts) => {
                        shown = Some(parts.clone());
                        waiting = true;
                        events.send(Event::Shown(parts));
                    }
                    Err(e) => {
                        events.send(Event::Failed(e));
                        break;
                    }
                }
                std::thread::sleep(FRAME.saturating_sub(start.elapsed()));
            }
        };
        if let Err(e) = std::thread::Builder::new().name("plugin".into()).spawn(work) {
            listener.events().send(Event::Failed(e.to_string()));
        }
        Self { inbox, _events: listener, told: None, parts: vec![], fresh: false }
    }

    pub fn tell(&mut self, state: State) {
        if self.told.as_deref() != Some(&state) {
            let state = Arc::new(state);
            let _ = self.inbox.send(Message::State(state.clone()));
            self.told = Some(state);
        }
    }

    pub fn input(&self, id: &str, input: Input) {
        let _ = self.inbox.send(Message::Input(id.to_owned(), input));
    }

    pub fn show(&mut self, parts: Vec<Part>) {
        self.parts = parts.into_iter().map(|p| Shown { place: p.place, view: Arc::new(p.view) }).collect();
        self.fresh = true;
    }

    /// To be called when the window is drawn.
    pub fn drawn(&mut self) {
        if std::mem::take(&mut self.fresh) {
            let _ = self.inbox.send(Message::Drawn);
        }
    }

    /// Everything that is shown, wherever.
    pub fn views(&self) -> impl Iterator<Item = &Arc<View>> {
        self.parts.iter().map(|p| &p.view)
    }

    /// What it shows in the middle of the window.
    pub fn stage(&self) -> Option<&Arc<View>> {
        self.parts.iter().find(|p| p.place == Place::Stage).map(|p| &p.view)
    }

    /// The title and the content of one of its pages.
    pub fn page(&self, page: &str) -> Option<(&str, &Arc<View>)> {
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
    pub view: Arc<View>,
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
                    Place::Page { .. } | Place::Stage => {}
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
    use sleep_plugin::ui::text;
    use sleep_plugin::{Open, Plugin as Draws};

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// Shows how often it has been clicked, and who we are.
    struct Counter(Client, u32);
    impl Draws for Counter {
        fn view(&mut self) -> Vec<Part> {
            vec![
                Part::after(Region::Strip, text(format!("{:?} {}", self.0.state().me, self.1))),
                Part::page("page", "Страница", text("")),
            ]
        }
        fn input(&mut self, id: &str, _: Input) {
            assert!(id != "bad", "expected in this test");
            self.1 += 1;
            self.0.ui().notify("нажато");
        }
    }

    fn start(open: Open) -> (Host, impl Fn() -> Result<Vec<Part>, String>) {
        let plugin = Plugin::new(Path::new("/plugins/counter"), Exports::new(open)).unwrap();
        let (tx, events) = mpsc::channel();
        let host = Host::start(plugin, PathBuf::new(), move |e| drop(tx.send(e)));
        let next = move || loop {
            match events.recv_timeout(WAIT).expect("an answer") {
                Event::Shown(parts) => return Ok(parts),
                Event::Failed(e) => return Err(e),
                Event::Action(action) => assert!(matches!(action, Action::Ui(ui::Action::Notify(t)) if t == "нажато")),
            }
        };
        (host, next)
    }

    #[test]
    fn a_plugin_draws_until_it_fails() {
        let (mut host, next) = start(|client| Ok(Box::new(Counter(client, 0))));
        // Before it knows anything it is not asked.
        host.input("early", Input::Click);
        host.tell(State { me: Some(7), ..State::default() });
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
    impl Draws for Animation {
        fn view(&mut self) -> Vec<Part> {
            self.1 += 1;
            self.0.ui().redraw();
            vec![Part::window(text(self.1.to_string()))]
        }
    }

    #[test]
    fn an_animation_rests_while_nobody_sees_it() {
        let exports = Exports::new(|client| Ok(Box::new(Animation(client, 0))));
        let plugin = Plugin::new(Path::new("/plugins/animation"), exports).unwrap();
        let (tx, events) = mpsc::channel();
        let mut host = Host::start(plugin, PathBuf::new(), move |e| drop(tx.send(e)));
        host.tell(State::default());
        for expected in ["1", "2", "3"] {
            let Ok(Event::Shown(parts)) = events.recv_timeout(WAIT) else { panic!("no picture") };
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
                view: Arc::new(text(*t)),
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
