//! A picture with sound that the user shows to the room, and showing those of others.
//!
//! What is shown, and how it is captured, encoded and mixed, is the plugin's own
//! business: the client takes a finished stream, and says how many bits there are for it.
//!
//! The other side of a call may use another plugin, so the picture is always H.264,
//! Annex B, up to the constrained high profile: no B-frames, one reference picture,
//! parameter sets in front of every keyframe, one access unit at a time, and the BT.601
//! matrix.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::Client;
use crate::events::Events;

/// What a plugin can ask for: see [`Client::stream`].
pub struct Stream<'a>(pub(crate) &'a Client);

pub enum Action {
    /// Something is to be shown in the room with this id.
    Start {
        room: i64,
        feed: Feed,
    },
    /// The plugin has ended the stream with this [id](Feed::id).
    End(u64),
    Watch(Watch),
}

impl Stream<'_> {
    /// Shows something to the others in this room, until the result and all its clones are
    /// dropped. Call it when there is something to see: the others are told at once.
    ///
    /// The client may end it as well, or not begin at all: if the user is not in that room,
    /// or shows something else. See [`Outgoing::is_over`].
    pub fn start(&self, room: i64) -> Outgoing {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let line = Arc::new(Line {
            id: NEXT.fetch_add(1, Relaxed),
            bitrate: AtomicU32::new(FIRST_BITRATE),
            keyframe: AtomicBool::new(false),
            over: AtomicBool::new(false),
            end: Mutex::default(),
        });
        self.0.ask(Action::Start { room, feed: Feed(line.clone()) });
        Outgoing(Arc::new(Sending { line, client: self.0.clone() }))
    }

    /// Offers to show what others stream. If several plugins do, the one that was switched
    /// on last is used.
    pub fn watch(&self, watch: Watch) {
        self.0.ask(Action::Watch(watch));
    }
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
    /// An access unit; the time is on a 90 kHz clock.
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

    /// Sends one access unit, in the order of the stream. The time is on a 90 kHz clock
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

/// A decoded picture: rows of 8-bit BGRA without gaps.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// What a viewer reports.
pub enum Shown {
    /// For the client to draw.
    Picture(Picture),
    /// The view shows pictures of this size from now on.
    Drawn { width: u32, height: u32 },
}

/// Takes the pictures of one viewer, from any thread.
#[derive(Clone)]
pub struct Pictures(Events<Shown>);

impl Pictures {
    /// For the client.
    pub fn new(events: Events<Shown>) -> Self {
        Self(events)
    }

    /// A picture for the client to draw: rows of `stride` bytes, 8-bit BGRA.
    pub fn send(&self, width: u32, height: u32, stride: u32, data: &[u8]) {
        let (row, stride) = (width as usize * 4, stride as usize);
        if row == 0 || height == 0 || stride < row {
            return eprintln!("skipping a picture of an impossible size");
        }
        let rows = &data[..stride * height as usize];
        let data =
            if stride == row { rows.to_vec() } else { rows.chunks(stride).flat_map(|r| &r[..row]).copied().collect() };
        self.0.send(Shown::Picture(Picture { width, height, data }));
    }

    /// The view shows pictures of this size: for the first one, and whenever
    /// the size changes.
    pub fn drawn(&self, width: u32, height: u32) {
        self.0.send(Shown::Drawn { width, height });
    }
}

/// Shows one stream. May be dropped on any thread.
pub trait Viewer: Send {
    /// Takes one access unit. `time` is on a 90 kHz clock, and may start anew.
    /// After an error, the next one is a keyframe.
    fn decode(&mut self, data: &[u8], time: u64) -> Result<(), String>;
    /// What it draws in, an `NSView` or an `HWND` of the main thread. Null if it
    /// sends pictures.
    ///
    /// The client puts it into its window, and from then on decides about its
    /// place and size; the plugin fits the picture into it, keeps its
    /// proportions, and leaves the rest black. The window may hold on to it for
    /// a moment after the viewer is dropped.
    fn view(&self) -> *mut c_void {
        std::ptr::null_mut()
    }
}

/// Runs on the main thread. If the flag is set, the viewer may have a view of its
/// own; otherwise it has to send pictures. Every plugin has to be able to do that:
/// if the window cannot take the view, the client opens another viewer without.
pub type Watch = fn(bool, Pictures) -> Result<Box<dyn Viewer>, String>;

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
        let start = || {
            let outgoing = client.stream().start(7);
            let Ok(Any::Stream(Action::Start { room: 7, feed })) = actions.try_recv() else { panic!("no stream") };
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
}
