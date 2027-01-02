//! Somebody's stream on the stage, from the button to the last picture.

#[path = "../../video-common/tests/common/mod.rs"]
mod common;

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use common::{Desk, ROOM, WAIT, elements, until};
use sleep_plugin::events::Listener;
use sleep_plugin::state::{self, Person, State, Voice};
use sleep_plugin::stream::{self, Codec, Packet, Received, Sink};
use sleep_plugin::ui::{self, Input, Part, Place, Surface, What};
use sleep_plugin::{Action, Plugin};
use sleep_watch_common::watching::{Decoders, Pictures, Viewer, Watcher};

const ANN: i64 = 7;
const BOB: i64 = 8;

/// Sends what it decodes as pixels. Refuses data that starts with 255.
struct TestViewer(Pictures);
impl Viewer for TestViewer {
    fn decode(&mut self, data: &[u8], _: u64) -> Result<(), String> {
        if data[0] == 255 {
            return Err("expected in this test".into());
        }
        self.0.send(1, 1, 4, &[data[0]; 4]);
        Ok(())
    }
}

const OPEN: Decoders = &[(Codec::H264, |_, pictures| Ok(Box::new(TestViewer(pictures))))];

fn stream(number: u64, codec: Codec) -> state::Track {
    state::Track { name: number.to_string(), codec, on_request: true, group: None, note: String::new() }
}

/// In the same room as we.
fn ann_sends(desk: &Desk, tracks: Vec<state::Track>) {
    desk.show(|s| {
        sharing(s, &[(ANN, ROOM)]);
        s.people[0].voice.as_mut().unwrap().tracks = tracks;
    });
}

fn desk(name: &str) -> Desk {
    Desk::new(std::env::temp_dir().join(format!("sleep-{name}-{}", std::process::id())))
}

/// These show something, each in a room.
fn sharing(state: &mut State, who: &[(i64, i64)]) {
    (state.me, state.server, state.stage) = (Some(1), "a b".into(), true);
    let voice =
        |room| Voice {
            room,
            speaking: false,
            muted: false,
            deafened: false,
            tracks: vec![stream(3, Codec::H264)],
        };
    let person =
        |(id, room): &(i64, i64)| Person {
            id: *id, name: "Кто-то".into(), online: true, voice: Some(voice(*room))
        };
    state.people = who.iter().map(person).collect();
}

fn click(watcher: &mut Watcher, id: &str) {
    watcher.input(id, Input::Click);
}

/// What is on the stage.
fn surface_of(parts: &[Part]) -> Option<Surface> {
    let mut found = None;
    let stage = parts.iter().find(|p| p.place == Place::Stage)?;
    stage.view.walk(&mut |v| {
        if let What::Surface(surface) = &v.what {
            found = Some(surface.clone());
        }
    });
    found
}

/// The button of the stream that is open.
fn watched(watcher: &mut Watcher) -> Option<String> {
    let parts = watcher.view();
    let open = |tip: &String| ["Close stream", "Return to stream"].iter().any(|start| tip.starts_with(start));
    let buttons = elements(&parts).into_iter().filter(|(id, _)| id.starts_with("watch:"));
    let mut open = buttons.filter(|(_, view)| view.tooltip.as_ref().is_some_and(open));
    open.next().map(|(id, _)| id.to_owned())
}

/// Whether the stage says this somewhere.
fn reads(watcher: &mut Watcher, words: &str) -> bool {
    let mut found = false;
    for part in watcher.view().iter().filter(|p| p.place == Place::Stage) {
        part.view.walk(&mut |v| found |= matches!(&v.what, What::Text(text) if text.contains(words)));
    }
    found
}

fn shows_stage(desk: &Desk) -> bool {
    matches!(desk.next(), Action::Ui(ui::Action::ShowStage))
}

fn leaves(desk: &Desk, sink: &Sink) -> bool {
    matches!(desk.next(), Action::Stream(stream::Action::Leave(id)) if id == sink.id())
}

fn send(sink: &Sink, data: u8, keyframe: bool, contiguous: bool) {
    sink.send(Received::Packet(Packet { time: 0, data: [data].into(), keyframe, contiguous }));
}

#[test]
fn a_stream_is_shown_until_one_side_ends_it() {
    let desk = desk("watch");
    desk.show(|s| sharing(s, &[(1, ROOM), (ANN, ROOM), (BOB, ROOM)]));
    let mut watcher = Watcher::new(OPEN, desk.client.clone());
    let regions = |parts: &[Part]| parts.iter().map(|p| p.place.clone()).collect::<Vec<_>>();
    // A button for each of the others, nothing for us.
    assert_eq!(regions(&watcher.view()).len(), 2);
    click(&mut watcher, "watch:7:3");
    let (user, number, sink) = desk.sink();
    assert!(user == ANN && number == "3" && shows_stage(&desk));
    let (tx, asked) = channel();
    sink.attach(move || tx.send(()).unwrap_or_default());

    // What comes before there is a place for it waits.
    send(&sink, 3, true, true);
    let parts = watcher.view();
    let surface = surface_of(&parts).unwrap();
    let (tx, pictures) = channel();
    let listener = Listener::new(move |p: ui::Picture| tx.send(p.data[0]).unwrap_or_default());
    assert!(surface.open(true, ui::Pictures::new(listener.events())).unwrap().is_none());
    assert_eq!(pictures.recv_timeout(WAIT), Ok(3));
    until(|| reads(&mut watcher, "1×1"));
    assert_eq!(surface_of(&watcher.view()), Some(surface.clone()));

    // After a hole or an error it goes on with a keyframe.
    send(&sink, 4, false, false);
    assert_eq!(asked.recv_timeout(WAIT), Ok(()));
    send(&sink, 5, false, true);
    send(&sink, 6, true, true);
    send(&sink, 255, false, true);
    send(&sink, 7, false, true);
    send(&sink, 8, true, false);
    assert_eq!([pictures.recv_timeout(WAIT), pictures.recv_timeout(WAIT)], [Ok(6), Ok(8)]);

    // Covered by a page, the button brings it back.
    desk.show(|s| (sharing(s, &[(ANN, ROOM), (BOB, ROOM)]), s.stage = false).0);
    click(&mut watcher, "watch:7:3");
    assert!(shows_stage(&desk) && watched(&mut watcher).as_deref() == Some("watch:7:3"));
    desk.show(|s| sharing(s, &[(ANN, ROOM), (BOB, ROOM)]));
    // Another one takes its place.
    click(&mut watcher, "watch:8:3");
    assert!(leaves(&desk, &sink));
    let (user, _, other) = desk.sink();
    assert!(user == BOB && shows_stage(&desk));
    drop(other);
    assert!(surface_of(&watcher.view()).is_none() && watched(&mut watcher).is_none());
}

#[test]
fn a_slow_viewer_leaves_out_what_it_cannot_decode() {
    static GO: Mutex<Option<(Sender<u8>, Receiver<()>)>> = Mutex::new(None);
    struct Slow;
    impl Viewer for Slow {
        fn decode(&mut self, data: &[u8], _: u64) -> Result<(), String> {
            let go = GO.lock().unwrap();
            let (got, wait) = go.as_ref().unwrap();
            got.send(data[0]).unwrap();
            wait.recv_timeout(WAIT).map_err(|e| e.to_string())
        }
    }
    let ((tx, got), (go, wait)) = (channel(), channel());
    *GO.lock().unwrap() = Some((tx, wait));
    let desk = desk("slow");
    desk.show(|s| sharing(s, &[(ANN, ROOM)]));
    let mut watcher = Watcher::new(&[(Codec::H264, |_, _| Ok(Box::new(Slow)))], desk.client.clone());
    click(&mut watcher, "watch:7:3");
    let (.., sink) = desk.sink();
    let listener = Listener::new(|_| {});
    surface_of(&watcher.view()).unwrap().open(false, ui::Pictures::new(listener.events())).unwrap();
    /// This many pictures wait for the viewer.
    const QUEUE: u8 = 30;
    send(&sink, 0, true, true);
    assert_eq!(got.recv_timeout(WAIT), Ok(0));
    // One is being decoded, these wait, and the last two find no room.
    (1..=QUEUE + 2).for_each(|n| send(&sink, n, false, true));
    (0..=QUEUE).for_each(|_| go.send(()).unwrap());
    (1..=QUEUE).for_each(|n| assert_eq!(got.recv_timeout(WAIT), Ok(n)));
    // Of no use without them.
    send(&sink, 100, false, true);
    send(&sink, 101, true, true);
    go.send(()).unwrap();
    assert_eq!(got.recv_timeout(WAIT), Ok(101));
}

#[test]
fn a_click_leads_to_the_room_first() {
    let desk = desk("join");
    desk.show(|s| sharing(s, &[(ANN, 5)]));
    let mut watcher = Watcher::new(OPEN, desk.client.clone());
    click(&mut watcher, "watch:7:3");
    assert!(matches!(desk.next(), Action::Ui(ui::Action::Join(5))));
    watcher.view();
    // On the way.
    desk.show(|s| (sharing(s, &[(ANN, 5)]), (s.room, s.connected) = (Some(5), false)).0);
    watcher.view();
    assert!(desk.wants_nothing());
    desk.show(|s| (sharing(s, &[(ANN, 5)]), s.room = Some(5)).0);
    watcher.view();
    assert!(desk.sink().0 == ANN && shows_stage(&desk));

    // They stop before we are there: it is forgotten, even if they begin again.
    desk.show(|s| sharing(s, &[(ANN, 5)]));
    let mut watcher = Watcher::new(OPEN, desk.client.clone());
    click(&mut watcher, "watch:7:3");
    assert!(matches!(desk.next(), Action::Ui(ui::Action::Join(5))));
    desk.show(|s| sharing(s, &[]));
    watcher.view();
    arrives(&desk, &mut watcher);
    assert!(desk.wants_nothing() && watched(&mut watcher).is_none());
}

/// We are in the room now, and Ann shares something there.
fn arrives(desk: &Desk, watcher: &mut Watcher) {
    desk.show(|s| (sharing(s, &[(ANN, 5)]), s.room = Some(5)).0);
    watcher.view();
}

#[test]
#[ignore = "takes half a minute"]
fn a_click_is_forgotten_if_the_user_stays() {
    let desk = desk("stay");
    desk.show(|s| sharing(s, &[(ANN, 5)]));
    let mut watcher = Watcher::new(OPEN, desk.client.clone());
    click(&mut watcher, "watch:7:3");
    assert!(matches!(desk.next(), Action::Ui(ui::Action::Join(5))));
    std::thread::sleep(Duration::from_secs(31));
    watcher.view();
    arrives(&desk, &mut watcher);
    assert!(desk.wants_nothing() && watched(&mut watcher).is_none());
}

#[test]
fn every_stream_of_a_person_has_a_button() {
    let desk = desk("several");
    ann_sends(&desk, vec![stream(3, Codec::H264), stream(4, Codec::H264)]);
    let mut watcher = Watcher::new(OPEN, desk.client.clone());
    assert_eq!(watcher.view().len(), 2);
    click(&mut watcher, "watch:7:4");
    let (user, number, sink) = desk.sink();
    assert!((user, number.as_str()) == (ANN, "4") && shows_stage(&desk));
    // The other one takes its place.
    click(&mut watcher, "watch:7:3");
    assert!(leaves(&desk, &sink));
    let (_, number, _sink) = desk.sink();
    assert_eq!(number, "3");
    click(&mut watcher, "watch:7:9");
    assert_eq!(watched(&mut watcher).as_deref(), Some("watch:7:3"));
}

#[test]
fn what_cannot_be_decoded_is_left_alone() {
    let desk = desk("codecs");
    ann_sends(&desk, vec![stream(1, Codec::Av1)]);
    let mut watcher = Watcher::new(OPEN, desk.client.clone());
    assert!(watcher.view().is_empty());
    click(&mut watcher, "watch:7:1");
    assert!(desk.wants_nothing());
}

#[test]
fn a_viewer_that_does_not_open_ends_it() {
    let desk = desk("closed");
    desk.show(|s| sharing(s, &[(ANN, ROOM)]));
    let mut watcher = Watcher::new(&[(Codec::H264, |_, _| Err("нет декодера".into()))], desk.client.clone());
    click(&mut watcher, "watch:7:3");
    let (.., sink) = desk.sink();
    assert!(shows_stage(&desk));
    let surface = surface_of(&watcher.view()).unwrap();
    let listener = Listener::new(|_| {});
    assert!(surface.open(true, ui::Pictures::new(listener.events())).is_err());
    assert!(desk.notice().contains("нет декодера"));
    assert!(surface_of(&watcher.view()).is_none() && leaves(&desk, &sink));
}
