//! Stands in for the client.

// Every test file uses a part of it.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sleep_plugin::events::Listener;
use sleep_plugin::ext;
use sleep_plugin::state::State;
use sleep_plugin::stream::{self, Codec, Feed, Media, Sink};
use sleep_plugin::ui::{self, Part, View, What};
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

    /// The next thing the plugin asks for, except to be drawn, or extension registration.
    pub fn next(&self) -> Action {
        loop {
            match self.actions.recv_timeout(WAIT).expect("something is wanted") {
                Action::Ui(ui::Action::Redraw) | Action::Ext(ext::Action::Provide { .. } | ext::Action::Watch { .. } | ext::Action::Withdraw(_)) => {}
                action => return action,
            }
        }
    }

    pub fn wants_nothing(&self) -> bool {
        self.actions.try_iter().all(|a| matches!(a, Action::Ui(ui::Action::Redraw) | Action::Ext(_)))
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

    /// Something goes to the room.
    pub fn feed(&self) -> Feed {
        match self.next() {
            Action::Stream(stream::Action::Publish { spec, feed }) if spec.room == ROOM && spec.codec == Codec::H264 => {
                feed
            }
            _ => panic!("no stream"),
        }
    }

    /// Whose track is wanted, and its name.
    pub fn sink(&self) -> (i64, String, Sink) {
        match self.next() {
            Action::Stream(stream::Action::Receive { user, track, sink }) => (user, track, sink),
            _ => panic!("no stream is wanted"),
        }
    }

    pub fn ends(&self, feed: &Feed) -> bool {
        matches!(self.next(), Action::Stream(stream::Action::End(id)) if id == feed.id())
    }
}

/// What the others get.
#[derive(Clone, Default)]
pub struct Got(Arc<Mutex<Vec<(u8, u64)>>>, Arc<Mutex<Option<u64>>>);

impl Got {
    pub fn from(feed: &Feed) -> Self {
        let new = Self::default();
        let own = new.clone();
        feed.attach(move |media| match media {
            Media::DesiredBitrate(bps) => *own.1.lock().unwrap() = Some(bps),
            Media::Packet { time, data } => own.0.lock().unwrap().push((data[0], time)),
        });
        new
    }

    /// The first byte and the time of every picture since the last call.
    pub fn pictures(&self) -> Vec<(u8, u64)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    /// Desired bitrate last reported by the stream.
    pub fn desired_bitrate(&self) -> Option<u64> {
        *self.1.lock().unwrap()
    }
}

pub fn until(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < WAIT, "it takes too long");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Everything in these parts that has an id.
pub fn elements(parts: &[Part]) -> Vec<(&str, &View)> {
    let mut all = vec![];
    for part in parts {
        part.view.walk(&mut |v| all.extend(v.id.as_deref().map(|id| (id, v))));
    }
    all
}

pub fn element<'a>(parts: &'a [Part], id: &str) -> Option<&'a View> {
    elements(parts).into_iter().find(|(i, _)| *i == id).map(|(_, view)| view)
}

/// Where a slider is, and whether it can be moved.
pub fn slider(parts: &[Part], id: &str) -> Option<(f32, bool)> {
    match element(parts, id)?.what {
        What::Slider { value, enabled, .. } => Some((value, enabled)),
        _ => None,
    }
}
