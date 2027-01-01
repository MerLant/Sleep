//! The page for sharing a screen, as the user sees it.

#[path = "../../../crates/plugin-kit/tests/common/mod.rs"]
mod desk;

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use desk::{Desk, element, elements, slider, until};
use sleep_plugin::sound::{Control, Param};
use sleep_plugin::state::State;
use sleep_plugin::stream::{Action as Stream, Codec};
use sleep_plugin::ui::{self, Image, Input, Part, What};
use sleep_plugin::{Action, Plugin};
use sleep_plugin_kit::capture::{Kind, Request, Source, Start};
use sleep_plugin_kit::panel::{Offer, PAGE, RATES, SIZES, SharePage, add_pictures, option};
use sleep_plugin_kit::programs::{App, Listen, Sound};
use sleep_video_audio::{Sources, node};

/// Programs that are running, with `a` having two windows and `b` none. Nothing is known
/// about the sound of the other one.
fn sources() -> Result<Vec<Source>, String> {
    let source = |id: &str, kind| Source { id: id.into(), title: id.into(), kind, picture: None };
    Ok(vec![
        source("display:1", Kind::Screen),
        source("window:1", Kind::Window(Some("a".into()))),
        source("window:2", Kind::Window(Some("helper".into()))),
        source("window:3", Kind::Window(Some("a".into()))),
    ])
}

const CURSOR: Param = Param { id: "cursor", name: "", initial: 1.0, control: Control::Switch };

const NODE: &sleep_plugin::sound::Kind = &node("test");

/// What starts is told by `start`, and the sound has no permission.
const fn offer(start: Start) -> Offer {
    Offer {
        codec: Codec::H264,
        start,
        sources,
        sound: Some(Sound {
            node: NODE,
            apps: || Ok(["a", "b"].map(|a| App { id: a.into(), name: a.into() }).into()),
            listen: |failed| {
                Sources { within: |_| vec![], start: |listen, _| Err(format!("{listen:?} не сейчас")) }.listen(failed)
            },
        }),
        sizes: SIZES,
        rates: RATES,
        options: &[CURSOR],
    }
}

/// The page is in front of the user.
fn opened(state: &mut State) {
    state.page = Some(PAGE.into());
}

/// A page with a folder of its own.
struct Screen {
    desk: Desk,
    page: SharePage,
}

impl Screen {
    fn open(name: &str, offer: Offer) -> Self {
        let desk = Desk::new(std::env::temp_dir().join(format!("sleep-{name}-{}", std::process::id())));
        let mut new = Self { page: SharePage::new(offer, desk.client.clone()), desk };
        new.reopen();
        new
    }

    /// Closed, and opened again.
    fn reopen(&mut self) {
        self.desk.show(|_| {});
        self.page.view();
        self.desk.show(opened);
        self.page.view();
    }

    /// As after a restart.
    fn restart(&mut self, offer: Offer) {
        self.page = SharePage::new(offer, self.desk.client.clone());
        self.reopen();
    }

    fn click(&mut self, ids: &[&str]) {
        ids.iter().for_each(|id| self.page.input(id, Input::Click));
    }

    fn set(&mut self, id: &str, value: f32) {
        self.page.input(id, Input::Value(value));
    }

    /// How loud these are. `None` for what is muted.
    fn levels<const N: usize>(&mut self, places: [&str; N]) -> [Option<u32>; N] {
        let parts = self.page.view();
        places.map(|place| {
            let (volume, heard) = slider(&parts, &format!("volume:{place}")).unwrap();
            heard.then_some(volume as u32)
        })
    }

    fn can_start(&mut self) -> bool {
        enabled(&self.page.view())
    }

    fn is_shown(&mut self) -> bool {
        element(&self.page.view(), "stop").is_some()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.desk.client.data());
    }
}

fn enabled(parts: &[Part]) -> bool {
    matches!(element(parts, "start").unwrap().what, What::Button { enabled: true, .. })
}

/// Something else may be closed in the meantime, but only in this test.
static CLOSED: AtomicBool = AtomicBool::new(false);

#[test]
fn choices_become_a_request_and_are_remembered() {
    static STARTED: Mutex<Vec<Request>> = Mutex::new(vec![]);
    const OFFER: Offer = Offer {
        sources: || if CLOSED.load(Ordering::Relaxed) { Ok(vec![]) } else { sources() },
        ..offer(|request, sink| {
            STARTED.lock().unwrap().push(request);
            sink.packet(0, &[1]);
            Ok(Box::new(sink))
        })
    };
    // What is asked for by a click on the button.
    let request = |screen: &mut Screen| {
        let known = STARTED.lock().unwrap().len();
        screen.click(&["start"]);
        until(|| STARTED.lock().unwrap().len() > known);
        STARTED.lock().unwrap().last().unwrap().clone()
    };
    let mut screen = Screen::open("choices", OFFER);
    assert!(!screen.can_start());
    screen.click(&["source:window:1", "size:9", "nonsense"]);
    assert_eq!(screen.levels(["of:display:1", "of:window:1", "app:b"]), [None; 3]);
    let first = request(&mut screen);
    assert_eq!((first.source.as_str(), first.max_height, first.fps, first.adaptive), ("window:1", 1080, 60, true));

    // The next one has everything but the source, and only programs that run.
    screen.restart(OFFER);
    screen.click(&["size:1", "rate:0", "mute:app:a", "mute:app:gone"]);
    screen.set("volume:app:a", 70.0);
    screen.set("adaptive", 0.0);
    screen.restart(OFFER);
    assert!(!screen.can_start());
    assert_eq!(screen.levels(["of:window:1", "of:window:3", "app:b"]), [Some(70), Some(70), None]);
    screen.click(&["source:window:1"]);
    let next = request(&mut screen);
    assert_eq!((next.max_height, next.fps, next.adaptive), (1440, 30, false));

    // Shown already: it has a quality of its own, whatever is remembered.
    screen.reopen();
    assert!(screen.is_shown() && !screen.can_start());
    screen.restart(OFFER);
    screen.click(&["mute:of:display:1"]);
    screen.set("volume:of:display:1", 35.0);
    screen.restart(OFFER);
    assert_eq!(screen.levels(["of:display:1", "of:window:1"]), [Some(35), None]);
    // Also how loud a program was before it was muted.
    screen.click(&["mute:app:a"]);
    assert_eq!(screen.levels(["of:display:1", "of:window:1"]), [None, Some(70)]);

    // A window that has been closed in the meantime.
    screen.click(&["source:window:1"]);
    request(&mut screen);
    screen.reopen();
    screen.click(&["source:window:2"]);
    assert!(screen.can_start());
    CLOSED.store(true, Ordering::Relaxed);
    screen.click(&["look"]);
    assert!(!screen.can_start());
    // What is shown already may only be on another desktop.
    screen.reopen();
    let known = STARTED.lock().unwrap().len();
    screen.click(&["size:2"]);
    until(|| STARTED.lock().unwrap().len() > known);
    let last = STARTED.lock().unwrap().last().unwrap().clone();
    assert_eq!((last.source.as_str(), last.max_height), ("window:1", 2160));
}

#[test]
fn the_page_starts_and_changes_what_is_shown() {
    static STARTED: Mutex<Vec<Request>> = Mutex::new(vec![]);
    const OFFER: Offer = offer(|request, sink| {
        STARTED.lock().unwrap().push(request);
        sink.packet(0, &[1]);
        Ok(Box::new(sink))
    });
    let asked = |n: usize| {
        until(|| STARTED.lock().unwrap().len() >= n);
        STARTED.lock().unwrap()[n - 1].clone()
    };
    let mut screen = Screen::open("share", OFFER);
    // It does not look for windows before it is open.
    screen.desk.show(|_| {});
    assert_eq!(screen.page.view().len(), 1);
    screen.click(&["open"]);
    assert!(matches!(screen.desk.next(), Action::Ui(ui::Action::Open(page)) if page == PAGE));
    screen.click(&["source:window:1"]);
    screen.desk.show(opened);
    assert!(!screen.can_start());
    screen.click(&["start", "source:window:1", "mute:app:a", "mute:app:b"]);
    screen.set("cursor", 0.0);
    assert!(screen.can_start() && screen.desk.wants_nothing() && !screen.is_shown());
    screen.click(&["start"]);
    assert!(screen.desk.closes_the_page());
    let feed = screen.desk.feed();
    // The sound has no permission; the picture goes on.
    let notices = [screen.desk.notice(), screen.desk.notice()].concat();
    assert!(["a", "b"].iter().all(|app| notices.contains(&format!("{:?} не сейчас", Listen::App((*app).into())))));
    let request = asked(1);
    assert_eq!((request.source.as_str(), request.max_height), ("window:1", 1080));
    assert_eq!(option(&request.options, &CURSOR), 0.0);

    // Open again: the quality changes at once.
    screen.reopen();
    assert!(screen.is_shown() && !screen.can_start());
    screen.click(&["size:1"]);
    let better = asked(2);
    assert_eq!((better.source.as_str(), better.max_height), ("window:1", 1440));
    until(|| !screen.can_start());
    // Another window waits for the button.
    screen.click(&["source:window:2", "mute:app:b"]);
    assert!(screen.can_start());
    assert_eq!(STARTED.lock().unwrap().len(), 2);
    screen.click(&["start"]);
    assert_eq!(asked(3).source, "window:2");
    assert!(screen.desk.closes_the_page());
    screen.click(&["stop"]);
    assert!(screen.desk.ends(&feed) && screen.desk.closes_the_page());

    // The user leaves, or goes to another room.
    for room in [None, Some(9)] {
        screen.reopen();
        screen.click(&["source:window:1", "start"]);
        assert!(screen.desk.closes_the_page());
        let feed = screen.desk.feed();
        screen.desk.show(|state| state.room = room);
        screen.page.view();
        until(|| matches!(screen.desk.next(), Action::Stream(Stream::End(id)) if id == feed.id()));
        screen.reopen();
        assert!(!screen.is_shown());
    }
}

#[test]
fn every_sound_has_a_volume() {
    let mut screen = Screen::open("volumes", offer(|_, _| Err("не нужно".into())));
    let parts = screen.page.view();
    let ids = elements(&parts).into_iter().map(|(id, _)| id);
    let faders: Vec<_> = ids.filter_map(|id| id.strip_prefix("volume:")).collect();
    assert_eq!(faders, ["of:display:1", "of:window:1", "of:window:3", "app:b"]);
    let mut shared = 0;
    let hint = Some("Звук общий для всех окон a");
    parts.iter().for_each(|p| p.view.walk(&mut |v| shared += usize::from(v.tooltip.as_deref() == hint)));
    assert_eq!(shared, 2);

    // Of the computer, `a` in both of its windows, and `b`.
    let all = ["of:display:1", "of:window:1", "of:window:3", "app:b"];
    screen.click(&["mute:app:a", "mute:app:b"]);
    screen.set("volume:of:window:3", 40.0);
    assert_eq!(screen.levels(all), [None, Some(40), Some(40), Some(100)]);
    // Muted, it stays where it is, and comes back as loud.
    screen.click(&["mute:app:a"]);
    screen.set("volume:app:a", 90.0);
    assert_eq!(screen.levels(all), [None, None, None, Some(100)]);
    screen.click(&["mute:app:a"]);
    assert_eq!(screen.levels(all), [None, Some(40), Some(40), Some(100)]);
    // Everything has the programs in it.
    screen.click(&["mute:of:display:1"]);
    assert_eq!(screen.levels(all), [Some(100), None, None, None]);
    screen.click(&["mute:app:a"]);
    assert_eq!(screen.levels(all), [None, Some(40), Some(40), None]);
}

#[test]
fn pictures_find_their_sources() {
    let mut sources = sources().unwrap();
    let (tx, pictures) = std::sync::mpsc::channel();
    let picture = Image::Pixels { width: 1, height: 1, data: [0; 4].into() };
    tx.send((1, picture.clone())).unwrap();
    tx.send((9, picture.clone())).unwrap();
    drop(tx);
    add_pictures(&mut sources, &pictures);
    assert_eq!(sources.into_iter().map(|s| s.picture).collect::<Vec<_>>(), [None, Some(picture), None, None]);
}
