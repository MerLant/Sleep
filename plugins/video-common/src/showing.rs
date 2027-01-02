//! A screen that is being shown to the room, with the sound of programs.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use sleep_plugin::Client;
use sleep_plugin::stream::{Codec, Outgoing, Publish};

use crate::attempt;
use crate::capture::{Capture, Request, Start};
use crate::encoding::{FIRST_BITRATE, Needs};
use crate::programs::{Listen, Sound, Sounds};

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
    audio: Option<&'static str>,
    client: Client,
    room: i64,
    codec: Codec,
    turn: Mutex<Turn>,
}

/// Which capture the others see. While another one starts, the old one goes on.
struct Turn {
    over: bool,
    /// Begins with the first picture, so that the others are told only when there is one.
    outgoing: Option<Outgoing>,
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
            outgoing.set_desired_bitrate(needs.most.into());
        }
    }

    fn end(&mut self) {
        self.over = true;
        self.next = None;
        self.outgoing = None;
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
        let text = self.client.state().tf("video.not_switched", &[("reason", &reason)]);
        self.client.ui().notify(text);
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
                outgoing.set_desired_bitrate(needs.most.into());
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
            let Line { client, room, codec, .. } = &*self.line;
            let outgoing = client.stream().publish(Publish {
                room: *room,
                name: String::new(),
                codec: *codec,
                on_request: true,
                group: self.line.audio.map(str::to_owned),
                note: String::new(),
                confirm_leave: Some("channels.stream_will_stop".into()),
            });
            outgoing.set_desired_bitrate(needs.most.into());
            outgoing
        };
        turn.outgoing.get_or_insert_with(begin).send(time, data);
    }

    /// Bits per second there are for the picture now.
    pub fn bitrate(&self) -> u32 {
        let turn = self.line.turn();
        let Some(outgoing) = &turn.outgoing else { return FIRST_BITRATE };
        let state = self.line.client.state();
        let me = state.me.and_then(|id| state.people.iter().find(|p| p.id == id));
        let tracks = me.and_then(|p| p.voice.as_ref()).map(|v| &*v.tracks).unwrap_or_default();
        let video_count = tracks.iter().filter(|t| t.codec.is_video()).count().max(1) as u64;
        let audio_reserve = tracks.iter().filter(|t| !t.codec.is_video()).count() as u64 * 128_000;
        let ours = outgoing.uplink_bps().map_or(FIRST_BITRATE, |bps| {
            let others = 80_000 + audio_reserve;
            u32::try_from((bps * 85 / 100).saturating_sub(others) / video_count).unwrap_or(u32::MAX)
        });
        let viewers = outgoing.viewer_limit_bps().and_then(|b| u32::try_from(b).ok()).unwrap_or(u32::MAX);
        ours.min(viewers.max(turn.needs.least))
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
            let msg = self.line.client.state().tf("video.stopped", &[("reason", &reason)]);
            self.line.fail(msg);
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
            current: 1,
            shown: request,
            needs: Needs::default(),
            next: None,
            start: Instant::now(),
            offset: 0,
            last: 0,
        };
        let line = Arc::new(Line {
            audio: sound.map(|s| s.node.id),
            client: client.clone(),
            room,
            codec,
            turn: Mutex::new(turn),
        });
        let ((wishes, inbox), (wanted, heard)) = (channel(), channel());
        let _ = wanted.send(sounds);
        let new = Self { room, line: line.clone(), wishes: wishes.clone(), sounds: wanted };
        let work = {
            let line = line.clone();
            move || run(&line, start, sound, &wishes, &inbox, heard)
        };
        if let Err(e) = std::thread::Builder::new().name("share-screen".into()).spawn(work) {
            let msg = line.client.state().tf("video.start_failed", &[("error", &e)]);
            line.fail(msg);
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
        Err(e) => {
            let msg = line.client.state().tf("video.start_failed", &[("error", &e)]);
            return line.fail(msg);
        }
    };
    if let Some(sound) = sound {
        let own = line.clone();
        let hear = move || hear(&own, sound, &sounds);
        if let Err(e) = std::thread::Builder::new().name("share-sound".into()).spawn(hear) {
            let msg = line.client.state().tf("video.audio_failed", &[("error", &e)]);
            line.client.ui().notify(msg);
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

/// Captures what is wanted, until nobody can want anything any more.
fn hear(line: &Arc<Line>, sound: Sound, wanted: &Receiver<Sounds>) {
    let told = line.clone();
    let on_failed = move |sound: &Listen, e: String| {
        let state = told.client.state();
        let what = match sound {
            Listen::Everything => state.t("video.whole_computer"),
            Listen::App(name) => name.as_str(),
        };
        let turn = told.turn();
        if !turn.over {
            let text = state.tf("video.audio_failed_what", &[("what", &what), ("error", &e)]);
            told.client.ui().notify(text);
        }
    };
    let mut listening = (sound.listen)(Arc::new(on_failed));
    while let Ok(sounds) = wanted.recv() {
        // Only the last one counts, if the user was faster.
        listening(&wanted.try_iter().last().unwrap_or(sounds));
    }
}
