//! A screen that is being shown to the room, with the sound of programs.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use sleep_plugin::Client;
use sleep_plugin::stream::{Codec, Content, FIRST_BITRATE, Needs, Outgoing};

use crate::attempt;
use crate::capture::{Capture, Request, Start};
use crate::programs::{Listen, Listening, Sound, Sounds};

/// Shows what the user has chosen, until it is dropped. Never waits for a system that takes
/// long to start or stop a capture. The user is told if something fails.
///
/// Drop it when it [is over](Self::is_over), and when the user has left the
/// [room](Self::room).
pub struct Showing {
    room: i64,
    line: Arc<Line>,
    wishes: Sender<Wish>,
    sounds: Sender<Sounds>,
}

enum Wish {
    /// Something else, or in another quality.
    Switch(Request),
    /// The capture that was started last has taken over.
    TookOver,
    /// It has failed before that.
    Lost,
    Stop,
}

/// What all captures of a [`Showing`] have in common.
struct Line {
    client: Client,
    room: i64,
    codec: Codec,
    /// The note of both streams, by which [watching](crate::watching) finds the sound of a
    /// picture: nobody else has it.
    note: String,
    turn: Mutex<Turn>,
}

/// Which capture the others see. While another one starts, the old one goes on.
struct Turn {
    over: bool,
    /// Begins with the first picture, so that the others are told only when there is one.
    outgoing: Option<Outgoing>,
    /// Begins with the first sound.
    sound: Option<Outgoing>,
    /// Captures are counted from 1.
    current: u64,
    shown: Request,
    needs: Needs,
    /// Takes over with its first picture.
    next: Option<Next>,
    start: Instant,
    /// Every capture has a clock of its own; the stream has one.
    offset: u64,
    last: u64,
}

struct Next {
    capture: u64,
    request: Request,
    needs: Needs,
}

impl Turn {
    /// Time of a picture of the current capture in the stream.
    fn time(&mut self, time: u64) -> u64 {
        self.last = time + self.offset;
        self.last
    }

    fn take_over(&mut self, Next { capture, request, needs }: Next, time: u64) {
        (self.current, self.shown, self.needs) = (capture, request, needs);
        let now = self.start.elapsed().as_micros() as u64 * 9 / 100;
        self.offset = now.max(self.last + 1).saturating_sub(time);
        if let Some(outgoing) = &self.outgoing {
            outgoing.needs(needs);
        }
    }

    fn end(&mut self) {
        self.over = true;
        self.next = None;
        self.outgoing = None;
        self.sound = None;
    }
}

impl Line {
    fn turn(&self) -> MutexGuard<'_, Turn> {
        self.turn.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells the user, unless they have stopped it themself.
    fn fail(&self, text: String) {
        let mut turn = self.turn();
        if !turn.over {
            turn.end();
            self.client.ui().notify(text);
            self.client.ui().redraw();
        }
    }

    fn not_switched(&self, reason: &str) {
        self.client.ui().notify(format!("Показ не переключён, идёт прежний: {reason}"));
    }
}

/// Takes the pictures of one capture, from any thread. Those of a capture that is not shown,
/// or not any more, are ignored.
#[derive(Clone)]
pub struct Sink {
    line: Arc<Line>,
    wishes: Sender<Wish>,
    capture: u64,
}

impl Sink {
    /// To be called before the first picture, and whenever it changes.
    pub fn needs(&self, needs: Needs) {
        let mut turn = self.line.turn();
        if let Some(next) = turn.next.as_mut().filter(|n| n.capture == self.capture) {
            next.needs = needs;
        } else if turn.current == self.capture {
            turn.needs = needs;
            if let Some(outgoing) = &turn.outgoing {
                outgoing.needs(needs);
            }
        }
    }

    /// Sends one picture, in the order of the stream. The time is on a 90 kHz clock.
    pub fn packet(&self, time: u64, data: &[u8]) {
        // Held while sending, so that nothing comes after the end.
        let mut turn = self.line.turn();
        if turn.over || data.is_empty() {
            return;
        }
        if let Some(next) = turn.next.take_if(|n| n.capture == self.capture) {
            turn.take_over(next, time);
            let _ = self.wishes.send(Wish::TookOver);
            self.line.client.ui().redraw();
        }
        if turn.current != self.capture {
            return;
        }
        let (time, needs) = (turn.time(time), turn.needs);
        let begin = || {
            let Line { client, room, codec, note, .. } = &*self.line;
            let outgoing = client.stream().start(*room, Content::Picture(*codec), note.clone());
            outgoing.needs(needs);
            outgoing
        };
        turn.outgoing.get_or_insert_with(begin).picture(time, data);
    }

    /// Bits per second there are for the picture now.
    pub fn bitrate(&self) -> u32 {
        self.line.turn().outgoing.as_ref().map_or(FIRST_BITRATE, Outgoing::bitrate)
    }

    /// Whether to send a keyframe soon, even if the picture stands still. Every capture
    /// begins with one anyway.
    pub fn wants_keyframe(&self) -> bool {
        let turn = self.line.turn();
        turn.current == self.capture && turn.outgoing.as_ref().is_some_and(Outgoing::wants_keyframe)
    }

    /// It is over, without having been stopped.
    pub fn ended(&self, reason: &str) {
        let waited = self.line.turn().next.take_if(|n| n.capture == self.capture).is_some();
        if waited {
            self.line.not_switched(reason);
            let _ = self.wishes.send(Wish::Lost);
        } else if self.line.turn().current == self.capture {
            self.line.fail(format!("Показ остановлен: {reason}"));
            let _ = self.wishes.send(Wish::Stop);
        }
    }
}

impl Showing {
    /// Returns at once. The sound comes after the picture; if it fails, the picture goes on.
    pub fn start(
        client: &Client,
        room: i64,
        (start, codec): (Start, Codec),
        sound: Option<Sound>,
        request: Request,
        sounds: Sounds,
    ) -> Self {
        let turn = Turn {
            over: false,
            outgoing: None,
            sound: None,
            current: 1,
            shown: request,
            needs: Needs::default(),
            next: None,
            start: Instant::now(),
            offset: 0,
            last: 0,
        };
        let note = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos().to_string();
        let line = Arc::new(Line { client: client.clone(), room, codec, note, turn: Mutex::new(turn) });
        let ((wishes, inbox), (wanted, heard)) = (channel(), channel());
        let _ = wanted.send(sounds);
        let new = Self { room, line: line.clone(), wishes: wishes.clone(), sounds: wanted };
        let work = {
            let line = line.clone();
            move || run(&line, start, sound, &wishes, &inbox, heard)
        };
        if let Err(e) = std::thread::Builder::new().name("share-screen".into()).spawn(work) {
            line.fail(format!("Показ не запущен: {e}"));
        }
        new
    }

    pub fn room(&self) -> i64 {
        self.room
    }

    /// Shows this from now on. If it is something else, the others see what they have seen
    /// until that has started, and if it fails.
    pub fn change(&self, request: Request, sounds: Sounds) {
        let _ = self.sounds.send(sounds);
        let turn = self.line.turn();
        let wanted = turn.next.as_ref().map_or(&turn.shown, |n| &n.request);
        if *wanted != request {
            let _ = self.wishes.send(Wish::Switch(request));
        }
    }

    /// What the others see, or will see first.
    pub fn shown(&self) -> Request {
        self.line.turn().shown.clone()
    }

    /// Whether it has ended by itself, or by the client. It never begins again.
    pub fn is_over(&self) -> bool {
        let turn = self.line.turn();
        turn.over || turn.outgoing.as_ref().is_some_and(Outgoing::is_over)
    }
}

impl Drop for Showing {
    fn drop(&mut self) {
        self.line.turn().end();
        let _ = self.wishes.send(Wish::Stop);
    }
}

/// Runs the captures until it is over.
fn run(
    line: &Arc<Line>,
    start: Start,
    sound: Option<Sound>,
    wishes: &Sender<Wish>,
    inbox: &Receiver<Wish>,
    sounds: Receiver<Sounds>,
) {
    let begin = |capture, request| {
        let sink = Sink { line: line.clone(), wishes: wishes.clone(), capture };
        attempt(|| start(request, sink))
    };
    let first = line.turn().shown.clone();
    let mut current = match begin(1, first) {
        Ok(capture) => capture,
        Err(e) => return line.fail(format!("Показ не запущен: {e}")),
    };
    if let Some(sound) = sound {
        let own = line.clone();
        let hear = move || hear(&own, sound, &sounds);
        if let Err(e) = std::thread::Builder::new().name("share-sound".into()).spawn(hear) {
            line.client.ui().notify(format!("Звук показа не передаётся: {e}"));
        }
    }
    let mut next = None::<(u64, Capture)>;
    let mut started = 1;
    for wish in inbox {
        // Never dropped with the lock: that waits for the capture, which may be about to send.
        match wish {
            Wish::Switch(request) => {
                started += 1;
                // Whatever has not taken over by now never will.
                let now = {
                    let mut turn = line.turn();
                    if turn.over {
                        return;
                    }
                    turn.next = Some(Next { capture: started, request: request.clone(), needs: Needs::default() });
                    turn.current
                };
                if let Some((_, capture)) = next.take_if(|(capture, _)| *capture == now) {
                    current = capture;
                }
                drop(next.take());
                match begin(started, request) {
                    Ok(capture) => next = Some((started, capture)),
                    Err(e) => {
                        // Unless it has said so itself.
                        let waited = line.turn().next.take_if(|n| n.capture == started).is_some();
                        if waited {
                            line.not_switched(&e);
                        }
                    }
                }
            }
            Wish::TookOver => {
                let now = line.turn().current;
                if let Some((_, capture)) = next.take_if(|(capture, _)| *capture == now) {
                    current = capture;
                }
            }
            Wish::Lost => {
                // Unless another one has been started since, or it has taken over.
                let turn = line.turn();
                let (waits, now) = (turn.next.is_some(), turn.current);
                drop(turn);
                if !waits && next.as_ref().is_some_and(|(capture, _)| *capture != now) {
                    next = None;
                }
            }
            Wish::Stop => break,
        }
    }
    drop((current, next));
}

/// Sends what is wanted, until nobody can want anything any more.
fn hear(line: &Arc<Line>, sound: Sound, wanted: &Receiver<Sounds>) {
    let (to, told) = (line.clone(), line.clone());
    let on_samples = move |samples: &[f32]| {
        let mut turn = to.turn();
        // It comes after the picture.
        if turn.outgoing.is_some() {
            let begin = || to.client.stream().start(to.room, Content::Sound, to.note.clone());
            turn.sound.get_or_insert_with(begin).sound(samples);
        }
    };
    let on_failed = move |sound: &Listen, e: String| {
        let what = match sound {
            Listen::Everything => "весь компьютер",
            Listen::App(name) => name,
        };
        let turn = told.turn();
        if !turn.over {
            told.client.ui().notify(format!("Звук показа не передаётся ({what}): {e}"));
        }
    };
    let mut listening = Listening::new(sound, on_samples, on_failed);
    while let Ok(sounds) = wanted.recv() {
        // Only the last one counts, if the user was faster.
        listening.set(&wanted.try_iter().last().unwrap_or(sounds));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::encoding::{Encoder, EncoderConfig, Encoding, Frames, OnPacket};
    use crate::testing::{Desk, Got, ROOM, WAIT, until};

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
        apps: || Ok(vec![]),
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
        let (_, note, feed) = desk.started();
        let (content, same, heard) = desk.started();
        assert!(content == Content::Sound && same == note);
        let got = Got::from(&heard);
        until(|| got.sound() > 0);
        // Another program at any time, without another capture of the picture.
        showing.change(showing.shown(), program("2"));
        until(|| got.sound() > 0);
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
}
