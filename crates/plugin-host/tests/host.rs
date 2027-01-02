use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use sleep_plugin::export::Exports;
use sleep_plugin::state::State;
use sleep_plugin::ui::{self, Input, Part, Region, text};
use sleep_plugin::{Action, Client, Open, Plugin as Draws};
use sleep_plugin_host::host::*;
use sleep_plugin_host::loader::Plugin;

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
    assert!(next().unwrap_err().contains("panicked"));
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
    let shows = |texts: &[(i64, &str)]| {
        let (mut host, _) = start(|_| Ok(Box::new(())));
        host.show(texts.iter().map(|(id, t)| Part::after(Region::Message(*id), text(*t))).collect());
        Parts::collect([("one", &host)].into_iter())
    };
    let before = shows(&[(1, "a")]);
    assert!(before.same_messages(&shows(&[(1, "a")])));
    for other in [&[(1, "b")][..], &[(2, "a")], &[], &[(1, "a"), (2, "a")]] {
        assert!(!before.same_messages(&shows(other)));
    }
}
