//! From the capture to the room.

mod common;
#[path = "../../video-common/tests/common/mod.rs"]
mod desk;
use common::Heard;

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};

use desk::{Desk, Got, ROOM, WAIT, until};
use sleep_plugin::stream::{Codec, Needs};
use sleep_video_audio::{Sources, node};
use sleep_video_common::capture::{Capture, Request, Sink, Start};
use sleep_video_common::encoding::{Encoder, EncoderConfig, Encoding, Frames, OnPacket};
use sleep_video_common::programs::{Listen, Sound, Sounds};
use sleep_video_common::showing::Showing;

fn request(source: &str) -> Request {
    let (source, options) = (source.into(), Default::default());
    Request { source, max_width: 640, max_height: 360, fps: 60, adaptive: true, options }
}

fn show(desk: &Desk, start: Start, sound: Option<Sound>, source: &str, sounds: Sounds) -> Showing {
    Showing::start(&desk.client, ROOM, (start, Codec::H264), sound, request(source), sounds)
}

// ---- with an encoder ----

/// Goes on capturing, but nothing changes.
struct TestCapture {
    sink: Sink,
    _frames: Frames<u8>,
}
impl Drop for TestCapture {
    fn drop(&mut self) {
        // Too late: must not reach the user.
        self.sink.ended("поздно");
    }
}

/// "Captures" single bytes, and encodes them together with the bitrate.
fn encoded(request: Request, sink: Sink) -> Result<Capture, String> {
    let size = match request.source.as_str() {
        "good" => (1280, 720),
        "hd" => (1920, 1080),
        "wide" => (30_000, 100),
        "bad" => return Err("нет доступа".into()),
        _ => panic!("expected in this test"),
    };
    let (encoding, frames) = Encoding::start(&request, sink.clone(), TestEncoder::open)?;
    frames.send(7, size);
    Ok(Box::new(encoding.fed_by(TestCapture { sink, _frames: frames })))
}

struct TestEncoder(EncoderConfig, OnPacket);
impl TestEncoder {
    fn open(config: EncoderConfig, packets: OnPacket) -> Result<Self, String> {
        if config.height < 100 { Err("слишком узко".into()) } else { Ok(Self(config, packets)) }
    }
}
impl Encoder for TestEncoder {
    type Frame = u8;
    fn encode(&mut self, _: &u8, time: u64, keyframe: bool) -> Result<(), String> {
        let megabits = (self.0.bitrate / 1_000_000) as u8;
        (self.1)(time, keyframe, &[megabits + if keyframe { 100 } else { 0 }]);
        Ok(())
    }
    fn set_rate(&mut self, bitrate: u32, _: u32) {
        self.0.bitrate = bitrate;
    }
}

#[test]
fn a_still_picture_is_refined_and_then_rests() {
    let desk = Desk::new("".into());
    let showing = show(&desk, encoded, None, "good", Sounds::new());
    let feed = desk.feed();
    // As if somebody began to watch only now.
    std::thread::sleep(std::time::Duration::from_millis(900));
    let got = Got::from(&feed);
    let next = || {
        let next = Mutex::new(vec![]);
        until(|| {
            next.lock().unwrap().extend(got.pictures());
            !next.lock().unwrap().is_empty()
        });
        next.into_inner().unwrap().iter().map(|(data, _)| *data).collect::<Vec<_>>()
    };
    assert_eq!(next(), [101]);
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(got.pictures().is_empty());
    // More bits than the picture needs are not used; fewer than are of any use, neither.
    for (bitrate, expected) in [(0, 100), (90_000_000, 101)] {
        feed.set_bitrate(bitrate);
        std::thread::sleep(std::time::Duration::from_millis(150));
        feed.request_keyframe();
        assert_eq!(next(), [expected]);
    }
    drop(showing);
    assert!(desk.ends(&feed) && desk.wants_nothing());
}

#[test]
fn slow_viewers_do_not_bring_it_down_to_nothing() {
    let needs = |adaptive| {
        let desk = Desk::new("".into());
        let (max_width, max_height) = (1920, 1080);
        let request = Request { max_width, max_height, adaptive, ..request("hd") };
        let start: (Start, _) = (encoded, Codec::H264);
        let _showing = Showing::start(&desk.client, ROOM, start, None, request, Sounds::new());
        let got = Got::from(&desk.feed());
        until(|| got.needs().is_some());
        got.needs().unwrap()
    };
    assert_eq!(needs(true), Needs { most: 7_464_960, least: 1_866_240 });
    assert_eq!(needs(false).least, needs(false).most);
}

#[test]
fn what_does_not_start_is_reported_once() {
    for (source, reason) in [("bad", "нет доступа"), ("panics", "паника"), ("wide", "слишком узко")]
    {
        let desk = Desk::new("".into());
        let showing = show(&desk, encoded, None, source, Sounds::new());
        assert!(desk.notice().contains(reason));
        assert!(showing.is_over());
        drop(showing);
        assert!(desk.wants_nothing());
    }
}

// ---- with sound ----

/// Starts when the test lets it, like a system that asks for permission.
fn slow(_: Request, sink: Sink) -> Result<Capture, String> {
    GO.lock().unwrap().as_ref().unwrap().recv_timeout(WAIT).map_err(|e| e.to_string())?;
    sink.packet(0, &[1]);
    Ok(Box::new(Running))
}
static GO: Mutex<Option<Receiver<()>>> = Mutex::new(None);
static STOPPED: Mutex<Option<Sender<()>>> = Mutex::new(None);

struct Running;
impl Drop for Running {
    fn drop(&mut self) {
        let _ = STOPPED.lock().unwrap().as_ref().unwrap().send(());
    }
}

/// Plays all the time, or has no permission.
const LOUD: Sound = Sound {
    node: &node("test"),
    apps: || Ok(vec![]),
    listen: |failed| {
        Sources {
            within: |_| vec![],
            start: |listen, sink| {
                if listen == Listen::Everything {
                    return Err("нет доступа".into());
                }
                let (stop, stopped) = channel::<()>();
                std::thread::spawn(move || {
                    while stopped.try_recv() == Err(std::sync::mpsc::TryRecvError::Empty) {
                        sink.samples(vec![0.1; 960]);
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                });
                Ok(Box::new(stop))
            },
        }
        .listen(failed)
    },
};

#[test]
fn a_slow_start_holds_nothing_up_and_can_be_stopped() {
    let ((go, waits), (gone, stopped)) = (channel(), channel());
    (*GO.lock().unwrap(), *STOPPED.lock().unwrap()) = (Some(waits), Some(gone));
    let desk = Desk::new("".into());
    let program = |id: &str| Sounds::from([(Listen::App(id.into()), 100)]);

    // Stopped before it was ready: nobody ever hears of it, and it stops, too.
    drop(show(&desk, slow, Some(LOUD), "screen", program("1")));
    go.send(()).unwrap();
    stopped.recv_timeout(WAIT).unwrap();
    assert!(desk.wants_nothing());

    let showing = show(&desk, slow, Some(LOUD), "screen", program("1"));
    go.send(()).unwrap();
    let feed = desk.feed();
    let mut heard = Heard::new(LOUD.node);
    until(|| heard.next()[0][0] > 0.05);
    // Another program at any time, without another capture of the picture.
    showing.change(showing.shown(), program("2"));
    until(|| heard.next()[0][0] == 0.0);
    until(|| heard.next()[0][0] > 0.05);
    assert!(stopped.try_recv().is_err());
    // The client ends it.
    drop(feed);
    assert!(showing.is_over());
    drop(showing);
    stopped.recv_timeout(WAIT).unwrap();

    // Without sound the picture goes on.
    let desk = Desk::new("".into());
    let showing = show(&desk, slow, Some(LOUD), "screen", Sounds::from([(Listen::Everything, 100)]));
    go.send(()).unwrap();
    let feed = desk.feed();
    assert!(desk.notice().contains("нет доступа"));
    assert!(!showing.is_over() && stopped.try_recv().is_err());
    drop(showing);
    assert!(desk.ends(&feed));
    stopped.recv_timeout(WAIT).unwrap();
}

// ---- one after the other ----

static SINKS: Mutex<Vec<(String, Sink)>> = Mutex::new(vec![]);
static GONE: Mutex<Vec<String>> = Mutex::new(vec![]);

struct Named(String);
impl Drop for Named {
    fn drop(&mut self) {
        GONE.lock().unwrap().push(self.0.clone());
    }
}

/// Sends what the test sends for it.
fn named(request: Request, sink: Sink) -> Result<Capture, String> {
    if request.source == "closed" {
        return Err("окно закрыто".into());
    }
    SINKS.lock().unwrap().push((request.source.clone(), sink));
    Ok(Box::new(Named(request.source)))
}

#[test]
fn another_capture_takes_over_without_a_pause() {
    let sink = |name: &str| {
        until(|| SINKS.lock().unwrap().iter().any(|(n, _)| n == name));
        SINKS.lock().unwrap().iter().find(|(n, _)| n == name).unwrap().1.clone()
    };
    let gone = |names: &[&str]| until(|| *GONE.lock().unwrap() == names);
    let desk = Desk::new("".into());
    let showing = show(&desk, named, None, "a", Sounds::new());
    let a = sink("a");
    a.packet(900_000, &[0]);
    let feed = desk.feed();
    let got = Got::from(&feed);
    a.packet(900_001, &[1]);

    // It has started, but has no picture yet.
    showing.change(request("b"), Sounds::new());
    let b = sink("b");
    a.packet(900_002, &[2]);
    assert_eq!(showing.shown().source, "a");
    assert!(a.wants_keyframe() && !b.wants_keyframe());
    b.packet(0, &[3]);
    assert_eq!(showing.shown().source, "b");
    a.packet(900_003, &[4]);
    b.packet(10, &[5]);
    let pictures = got.pictures();
    assert_eq!(pictures.iter().map(|(data, _)| *data).collect::<Vec<_>>(), [1, 2, 3, 5]);
    assert!(pictures.windows(2).all(|w| w[0].1 < w[1].1) && pictures[3].1 - pictures[2].1 == 10, "{pictures:?}");
    gone(&["a"]);

    // One fails at once, one later: the old one goes on.
    showing.change(request("closed"), Sounds::new());
    assert!(desk.notice().contains("окно закрыто"));
    showing.change(request("broken"), Sounds::new());
    sink("broken").ended("нет кодировщика");
    assert!(desk.notice().contains("нет кодировщика"));
    gone(&["a", "broken"]);
    b.packet(20, &[6]);
    assert_eq!((got.pictures().len(), showing.is_over()), (1, false));
    // Then it ends for real.
    b.ended("источник закрыт");
    assert!(desk.ends(&feed) && desk.notice().contains("источник закрыт") && showing.is_over());
    gone(&["a", "broken", "b"]);
    b.packet(30, &[7]);
    assert!(got.pictures().is_empty());
}
