//! Stands in for the client.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sleep_plugin::events::Listener;
use sleep_plugin::state::State;
use sleep_plugin::stream::{self, Content, Feed, Media, Sink};
use sleep_plugin::ui;
use sleep_plugin::{Action, Client};

pub const WAIT: Duration = Duration::from_secs(5);
pub const ROOM: i64 = 1;

pub struct Desk {
    pub client: Client,
    actions: Receiver<Action>,
    _listener: Listener<Action>,
}

impl Desk {
    pub fn new(data: PathBuf) -> Self {
        let (tx, actions) = channel();
        let listener = Listener::new(move |a| drop(tx.send(a)));
        let new = Self { client: Client::new(listener.events(), PathBuf::new(), data), actions, _listener: listener };
        new.show(|_| {});
        new
    }

    /// In a room, and whatever else there is.
    pub fn show(&self, change: impl FnOnce(&mut State)) {
        let mut state = State { room: Some(ROOM), connected: true, ..State::default() };
        change(&mut state);
        self.client.set_state(Arc::new(state));
    }

    /// The next thing the plugin asks for, except to be drawn.
    pub fn next(&self) -> Action {
        loop {
            match self.actions.recv_timeout(WAIT).expect("something is wanted") {
                Action::Ui(ui::Action::Redraw) => {}
                action => return action,
            }
        }
    }

    pub fn wants_nothing(&self) -> bool {
        self.actions.try_iter().all(|a| matches!(a, Action::Ui(ui::Action::Redraw)))
    }

    pub fn notice(&self) -> String {
        match self.next() {
            Action::Ui(ui::Action::Notify(text)) => text,
            _ => panic!("no notice"),
        }
    }

    pub fn closes_the_page(&self) -> bool {
        matches!(self.next(), Action::Ui(ui::Action::Close))
    }

    /// Something goes to the room: what it is, and its note.
    pub fn started(&self) -> (Content, String, Feed) {
        match self.next() {
            Action::Stream(stream::Action::Start { room: ROOM, content, note, feed }) => (content, note, feed),
            _ => panic!("no stream"),
        }
    }

    pub fn feed(&self) -> Feed {
        let (content, _, feed) = self.started();
        assert!(matches!(content, Content::Picture(_)));
        feed
    }

    /// Whose stream is wanted, and its number.
    pub fn sink(&self) -> (i64, u64, Sink) {
        match self.next() {
            Action::Stream(stream::Action::Receive { user, stream, sink }) => (user, stream, sink),
            _ => panic!("no stream is wanted"),
        }
    }

    pub fn ends(&self, feed: &Feed) -> bool {
        matches!(self.next(), Action::Stream(stream::Action::End(id)) if id == feed.id())
    }
}

/// What the others get.
#[derive(Clone, Default)]
pub struct Got(Arc<Mutex<Vec<(u8, u64)>>>, Arc<Mutex<usize>>);

impl Got {
    pub fn from(feed: &Feed) -> Self {
        let new = Self::default();
        let own = new.clone();
        feed.attach(move |media| match media {
            Media::Needs(_) => {}
            Media::Picture { time, data } => own.0.lock().unwrap().push((data[0], time)),
            Media::Sound(samples) => *own.1.lock().unwrap() += samples.len(),
        });
        new
    }

    /// The first byte and the time of every picture since the last call.
    pub fn pictures(&self) -> Vec<(u8, u64)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    /// Samples since the last call.
    pub fn sound(&self) -> usize {
        std::mem::take(&mut self.1.lock().unwrap())
    }
}

pub fn until(done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < WAIT, "it takes too long");
        std::thread::sleep(Duration::from_millis(2));
    }
}
