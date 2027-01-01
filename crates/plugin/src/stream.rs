//! Pictures and sounds that the user sends to the room, and those of the others.
//!
//! The client only carries them. What is shown, and how it is captured, encoded and mixed, is
//! the plugin's own business: the client takes a finished stream, and says how many bits there
//! are for it. So is whom the user watches, and how that is decoded and drawn: the client hands
//! over what has arrived, and plays the sound.
//!
//! A stream is either a picture or a sound. There may be several at once, both to and from the
//! room, and the client does not know which of them belong together, nor what they are. If that
//! matters, plugins tell each other in the [note](crate::state::Stream::note) of a stream.
//!
//! The [codec](Codec) is up to the plugin that sends the picture. Whoever gets it can see that [beforehand](crate::state::Stream), and should
//! leave alone what it cannot decode: nobody converts anything.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::Client;

/// Of a picture. Whatever it is, one picture is sent at a time, in the order in which they are
/// shown, every keyframe can be decoded without anything from before, and the colors follow the
/// BT.601 matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// Annex B, parameter sets in front of every keyframe. Up to the constrained high profile,
    /// with one reference picture, so that every decoder can take it.
    H264,
    /// Annex B, parameter sets in front of every keyframe. Main profile.
    H265,
    /// As H.265. Main 10 profile.
    H266,
    Vp8,
    Vp9,
    /// A temporal unit: OBUs with their sizes, the sequence header in front of every keyframe.
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Content {
    Picture(Codec),
    Sound,
}

/// What a plugin can ask for: see [`Client::stream`].
pub struct Stream<'a>(pub(crate) &'a Client);

pub enum Action {
    /// Something is to be shown in the room with this id.
    Start { room: i64, content: Content, note: String, feed: Feed },
    /// The plugin has ended the stream with this [id](Feed::id).
    End(u64),
    /// This stream of this user is wanted.
    Receive { user: i64, stream: u64, sink: Sink },
    /// The stream with this [id](Sink::id) is not wanted any more.
    Leave(u64),
}

impl Stream<'_> {
    /// Shows something to the others in this room, until the result and all its clones are
    /// dropped. Call it when there is something to see: the others are told at once.
    ///
    /// The client hands the `note` to the plugins of the others as it is. All pictures that go
    /// out at once share the connection equally.
    ///
    /// The client may end it as well, or not begin at all: if the user is not in that room,
    /// there are too many already, or the note is longer than 1024 bytes. See [`Outgoing::is_over`].
    pub fn start(&self, room: i64, content: Content, note: impl Into<String>) -> Outgoing {
        let line = Arc::new(Line {
            id: next(),
            bitrate: AtomicU32::new(FIRST_BITRATE),
            keyframe: AtomicBool::new(false),
            over: AtomicBool::new(false),
            end: Mutex::default(),
        });
        self.0.ask(Action::Start { room, content, note: note.into(), feed: Feed(line.clone()) });
        Outgoing(Arc::new(Sending { line, client: self.0.clone() }))
    }

    /// Gets one of the [streams](crate::state::Voice::streams) of a person in the user's room,
    /// until the result is dropped. Whoever asks for the same one later, also another plugin,
    /// ends it. So does the client when one of the two leaves or the person stops, or at once if
    /// there is nothing to get.
    ///
    /// If the connection is too slow for all that is received, the pictures of the one that was
    /// asked for last are paused first.
    ///
    /// `get` runs on threads of the client's and must not block. It begins with a keyframe.
    pub fn receive(&self, user: i64, stream: u64, mut get: impl FnMut(Received) + Send + 'static) -> Incoming {
        let pipe = Arc::new_cyclic(|own: &Weak<Pipe>| {
            let (own, client) = (own.clone(), self.0.clone());
            let id = next();
            let mut works = true;
            // This is compiled into the plugin, and only there its panics can be caught.
            let get = move |received| {
                if works && catch_unwind(AssertUnwindSafe(|| get(received))).is_err() {
                    works = false;
                    if let Some(pipe) = own.upgrade() {
                        pipe.over.store(true, Relaxed);
                    }
                    client.ask(Action::Leave(id));
                    client.ui().redraw();
                }
            };
            let wishes = Mutex::new(Wishes { volume: 1.0, answer: None });
            Pipe { id, over: AtomicBool::new(false), get: Mutex::new(Some(Box::new(get))), wishes }
        });
        self.0.ask(Action::Receive { user, stream, sink: Sink(pipe.clone()) });
        Incoming { pipe, client: self.0.clone() }
    }
}

/// An id for a stream, unlike all others of the plugin.
fn next() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Relaxed)
}

// ---- to the room ----

/// Bits per second for the picture until the network has been measured.
pub const FIRST_BITRATE: u32 = 2_000_000;

/// Bits per second for the picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Needs {
    /// More would not make it better.
    pub most: u32,
    /// Slow viewers do not bring it below that; they get the sound only.
    pub least: u32,
}

/// What goes through an [`Outgoing`].
#[derive(Debug, PartialEq)]
pub enum Media<'a> {
    Needs(Needs),
    /// As [`Codec`] says; the time is on a 90 kHz clock.
    Picture {
        time: u64,
        data: &'a [u8],
    },
    /// 48 kHz, left and right in turn, nominally -1 to 1.
    Sound(&'a [f32]),
}

struct Line {
    id: u64,
    bitrate: AtomicU32,
    keyframe: AtomicBool,
    over: AtomicBool,
    end: Mutex<End>,
}

type Take = Box<dyn FnMut(Media<'_>) + Send>;

/// Where the stream comes out.
#[derive(Default)]
struct End {
    needs: Needs,
    take: Option<Take>,
}

impl Line {
    fn end(&self) -> MutexGuard<'_, End> {
        self.end.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, media: Media<'_>) {
        if let Some(take) = &mut self.end().take {
            take(media);
        }
    }
}

/// The plugin's end of a stream, for any thread. Clones are the same stream.
#[derive(Clone)]
pub struct Outgoing(Arc<Sending>);

struct Sending {
    line: Arc<Line>,
    client: Client,
}

impl Drop for Sending {
    fn drop(&mut self) {
        self.client.ask(Action::End(self.line.id));
    }
}

impl Outgoing {
    /// To be called before the first picture, and whenever it changes.
    pub fn needs(&self, needs: Needs) {
        let mut end = self.0.line.end();
        end.needs = needs;
        if let Some(take) = &mut end.take {
            take(Media::Needs(needs));
        }
    }

    /// Sends one picture, encoded as [`Codec`] says. The time is on a 90 kHz clock
    /// that never goes back.
    ///
    /// While the picture stands still, send nothing, or a few that make it sharper.
    pub fn picture(&self, time: u64, data: &[u8]) {
        if !data.is_empty() {
            self.0.line.send(Media::Picture { time, data });
        }
    }

    /// 48 kHz, left and right in turn, nominally -1 to 1, as it is captured. While nothing
    /// sounds, send silence or nothing at all.
    pub fn sound(&self, samples: &[f32]) {
        if !samples.is_empty() {
            self.0.line.send(Media::Sound(samples));
        }
    }

    /// Bits per second there are for the picture now. Changes often; use less if the
    /// picture does not need as much.
    pub fn bitrate(&self) -> u32 {
        self.0.line.bitrate.load(Relaxed)
    }

    /// Whether somebody has begun to watch or lost a packet since this was last called.
    /// Send a keyframe soon then, even if the picture stands still.
    pub fn wants_keyframe(&self) -> bool {
        self.0.line.keyframe.swap(false, Relaxed)
    }

    /// Whether the client has ended it. It never begins again.
    pub fn is_over(&self) -> bool {
        self.0.line.over.load(Relaxed)
    }
}

/// The client's end of a stream. Dropping it waits for a call that is being made, and
/// ends the stream.
pub struct Feed(Arc<Line>);

impl Feed {
    /// Different for every stream of a plugin.
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// From now on, `take` gets what is sent, on the plugin's threads. The [needs](Needs)
    /// come first.
    pub fn attach(&self, mut take: impl FnMut(Media<'_>) + Send + 'static) {
        let mut end = self.0.end();
        take(Media::Needs(end.needs));
        end.take = Some(Box::new(take));
        self.request_keyframe();
    }

    pub fn set_bitrate(&self, bitrate: u32) {
        self.0.bitrate.store(bitrate, Relaxed);
    }

    pub fn request_keyframe(&self) {
        self.0.keyframe.store(true, Relaxed);
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.0.over.store(true, Relaxed);
        let take = self.0.end().take.take();
        drop(take);
    }
}

// ---- from the others ----

/// What comes out of an [`Incoming`].
#[derive(Debug, Clone, PartialEq)]
pub enum Received {
    Picture(Picture),
    /// Our connection is too slow for the picture, or fast enough again.
    Paused(bool),
    /// The last one: the client has ended it, or never begun.
    Ended,
}

/// As [`Codec`] says.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    /// On a 90 kHz clock, which may start anew.
    pub time: u64,
    pub data: Arc<[u8]>,
    pub keyframe: bool,
    /// Nothing between it and the one before was lost.
    pub contiguous: bool,
}

/// What the plugin wants of a stream it gets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ask {
    Keyframe,
    /// A factor for the sound; 1 changes nothing.
    Volume(f32),
}

type Get = Box<dyn FnMut(Received) + Send>;
type Answer = Box<dyn FnMut(Ask) + Send>;

struct Pipe {
    id: u64,
    over: AtomicBool,
    get: Mutex<Option<Get>>,
    wishes: Mutex<Wishes>,
}

struct Wishes {
    volume: f32,
    answer: Option<Answer>,
}

impl Pipe {
    fn wishes(&self) -> MutexGuard<'_, Wishes> {
        self.wishes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self) -> MutexGuard<'_, Option<Get>> {
        self.get.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The plugin's end of somebody's stream, for any thread. Dropping it ends it, and waits for
/// a call that is being made.
pub struct Incoming {
    pipe: Arc<Pipe>,
    client: Client,
}

impl Incoming {
    /// Different for every stream that is received.
    pub fn id(&self) -> u64 {
        self.pipe.id
    }

    /// Asks the sender for a keyframe, after which the picture can be decoded again. Not too
    /// often: everybody who watches gets it.
    pub fn request_keyframe(&self) {
        if let Some(answer) = &mut self.pipe.wishes().answer {
            answer(Ask::Keyframe);
        }
    }

    /// A factor for the sound, 1 at first. The client plays it with everything else the user
    /// hears.
    pub fn set_volume(&self, volume: f32) {
        let mut wishes = self.pipe.wishes();
        wishes.volume = volume;
        if let Some(answer) = &mut wishes.answer {
            answer(Ask::Volume(volume));
        }
    }

    /// Whether the client has ended it. It never begins again.
    pub fn is_over(&self) -> bool {
        self.pipe.over.load(Relaxed)
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        let get = self.pipe.get().take();
        drop(get);
        self.client.ask(Action::Leave(self.pipe.id));
    }
}

/// The client's end of somebody's stream. Dropping it ends the stream.
pub struct Sink(Arc<Pipe>);

impl Sink {
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// From now on, `answer` gets what the plugin wants, on its threads. The volume comes
    /// first.
    pub fn attach(&self, mut answer: impl FnMut(Ask) + Send + 'static) {
        let mut wishes = self.0.wishes();
        answer(Ask::Volume(wishes.volume));
        wishes.answer = Some(Box::new(answer));
    }

    pub fn send(&self, received: Received) {
        if let Some(get) = &mut *self.0.get() {
            get(received);
        }
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        self.0.over.store(true, Relaxed);
        let answer = self.0.wishes().answer.take();
        drop(answer);
        self.send(Received::Ended);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;
    use crate::Action as Any;
    use crate::events::Listener;

    #[test]
    fn a_stream_lasts_until_one_side_ends_it() {
        let (tx, actions) = mpsc::channel();
        let listener = Listener::new(move |a| drop(tx.send(a)));
        let client = Client::new(listener.events(), "".into(), "".into());
        let content = Content::Picture(Codec::Av1);
        let start = || {
            let outgoing = client.stream().start(7, content, "mine");
            let Ok(Any::Stream(Action::Start { room: 7, content: c, note, feed })) = actions.try_recv() else {
                panic!("no stream")
            };
            assert_eq!((c, note.as_str()), (content, "mine"));
            (outgoing, feed)
        };
        let (outgoing, feed) = start();
        let needs = Needs { most: 9, least: 3 };
        // The client is not ready yet; it learns only what it cannot do without.
        outgoing.needs(needs);
        outgoing.picture(0, &[1]);
        let (tx, got) = mpsc::channel();
        feed.attach(move |media| drop(tx.send(format!("{media:?}"))));
        assert!(outgoing.wants_keyframe() && !outgoing.wants_keyframe());
        outgoing.picture(5, &[2]);
        outgoing.clone().sound(&[0.5; 2]);
        outgoing.sound(&[]);
        let expected = [Media::Needs(needs), Media::Picture { time: 5, data: &[2] }, Media::Sound(&[0.5; 2])];
        assert_eq!(got.try_iter().collect::<Vec<_>>(), expected.map(|m| format!("{m:?}")));
        assert_eq!(outgoing.bitrate(), FIRST_BITRATE);
        feed.set_bitrate(5);
        assert_eq!(outgoing.bitrate(), 5);

        // The client ends it.
        assert!(!outgoing.is_over());
        drop(feed);
        outgoing.picture(6, &[3]);
        assert!(outgoing.is_over() && got.recv().is_err() && actions.try_recv().is_err());

        // The plugin ends it.
        let (outgoing, feed) = start();
        let clone = outgoing.clone();
        drop(outgoing);
        assert!(actions.try_recv().is_err());
        drop(clone);
        assert!(matches!(actions.try_recv(), Ok(Any::Stream(Action::End(id))) if id == feed.id()));
    }

    #[test]
    fn what_others_stream_comes_until_one_side_ends_it() {
        let (tx, actions) = mpsc::channel();
        let listener = Listener::new(move |a| drop(tx.send(a)));
        let client = Client::new(listener.events(), "".into(), "".into());
        let start = || {
            let (tx, got) = mpsc::channel();
            let get = move |received| {
                assert!(received != Received::Paused(false), "expected in this test");
                drop(tx.send(received));
            };
            let incoming = client.stream().receive(7, 3, get);
            let Ok(Any::Stream(Action::Receive { user: 7, stream: 3, sink })) = actions.try_recv() else {
                panic!("not asked")
            };
            (incoming, sink, got)
        };
        let left = |id| matches!(actions.try_recv(), Ok(Any::Stream(Action::Leave(of))) if of == id);

        let (incoming, sink, got) = start();
        // The client is not ready yet; it learns only what it cannot do without.
        incoming.set_volume(0.5);
        incoming.request_keyframe();
        let (tx, asked) = mpsc::channel();
        sink.attach(move |ask| tx.send(ask).unwrap_or_default());
        incoming.request_keyframe();
        incoming.set_volume(2.0);
        assert_eq!(asked.try_iter().collect::<Vec<_>>(), [Ask::Volume(0.5), Ask::Keyframe, Ask::Volume(2.0)]);
        let picture = Picture { time: 1, data: [1].into(), keyframe: true, contiguous: true };
        sink.send(Received::Picture(picture.clone()));
        // The client ends it.
        drop(sink);
        assert!(incoming.is_over() && asked.recv().is_err());
        assert_eq!(got.try_iter().collect::<Vec<_>>(), [Received::Picture(picture), Received::Ended]);
        let id = incoming.id();
        drop(incoming);
        assert!(left(id));

        // The plugin ends it: nothing comes any more.
        let (incoming, sink, got) = start();
        drop(incoming);
        sink.send(Received::Paused(true));
        assert!(left(sink.id()) && got.recv().is_err());

        // It fails, which is no harm to the client.
        let (incoming, sink, got) = start();
        sink.send(Received::Paused(false));
        sink.send(Received::Paused(true));
        assert!(incoming.is_over() && left(sink.id()) && got.try_recv().is_err());
    }
}
