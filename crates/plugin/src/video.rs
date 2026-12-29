//! Showing the user's screen and watching those of others. A plugin does one of
//! the two or both: see [`Video`].

use std::ffi::c_void;
use std::sync::Arc;

use crate::events::Events;
use crate::panel::{Panel, Values};
use crate::ui::Image;

/// Something that can be shown: a screen or a window.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub id: String,
    pub title: String,
    pub kind: Kind,
    /// What it looks like now, no larger than a [`PREVIEW`]. `None` if the system does
    /// not tell.
    pub picture: Option<Image>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Screen,
    /// With the `id` of the [`App`](crate::sound::App) it belongs to, if that is known.
    Window(Option<String>),
}

/// The largest width and height of a [picture](Source::picture).
pub const PREVIEW: (u32, u32) = (416, 234);

/// What the user has chosen in the plugin's [panel](Panel). The stream should fit
/// into the limits, keep the proportions, and have even sides.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// The `id` of a [`Source`].
    pub source: String,
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    /// Whether fewer frames may be sent while the network does not take enough bits, and
    /// fewer bits while a viewer cannot take them.
    pub adaptive: bool,
    /// Whatever else the panel has to tell the plugin's `start`.
    pub options: Values,
}

#[derive(Debug)]
pub enum ShareEvent {
    /// The stream has this size from now on, and would use this many bits per
    /// second at most.
    Format { width: u32, height: u32, bitrate: u32 },
    /// An access unit; the time is on a 90 kHz clock.
    Packet { time: u64, keyframe: bool, data: Arc<[u8]> },
    /// It ended by itself, e.g. the window was closed.
    Ended(String),
}

/// Takes the stream of one share, from any thread. Silent once it is stopped.
#[derive(Clone)]
pub struct Sink(Events<ShareEvent>);

impl Sink {
    /// For the client.
    pub fn new(events: Events<ShareEvent>) -> Self {
        Self(events)
    }

    /// The stream has this size, and would use this many bits per second at most.
    /// To be called before the first packet, and whenever the size changes.
    pub fn format(&self, width: u32, height: u32, bitrate: u32) {
        self.0.send(ShareEvent::Format { width, height, bitrate });
    }

    /// Sends one access unit, in the order of the stream.
    pub fn packet(&self, time: u64, keyframe: bool, data: &[u8]) {
        if !data.is_empty() {
            self.0.send(ShareEvent::Packet { time, keyframe, data: data.into() });
        }
    }

    /// It is over, without having been stopped.
    pub fn ended(&self, reason: &str) {
        self.0.send(ShareEvent::Ended(reason.into()));
    }
}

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

/// A screen that is being shown, starting with a keyframe. Several may exist at
/// once. Dropping it stops that. [`Encoding`](crate::sharing::Encoding) does most
/// of the work.
///
/// While the picture stands still, it sends nothing, or a few packets that make it
/// sharper.
pub trait Share: Send {
    /// The network takes this many bits per second now. Called often; use less if
    /// the picture does not need as much.
    fn set_bitrate(&mut self, bitrate: u32);
    /// Somebody has begun to watch, or lost a packet. Send a keyframe soon, even if
    /// the picture stands still.
    fn request_keyframe(&mut self);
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

pub type OpenPanel = fn(&Values, Option<&Request>) -> Result<Box<dyn Panel>, String>;
pub type StartShare = fn(Request, u32, Sink) -> Result<Box<dyn Share>, String>;

#[derive(Clone, Copy)]
pub struct Sharing {
    /// Where the user chooses what to show, and how. Gets what the last one wanted to
    /// remember. If something is shown already, also what: the user may change it.
    pub panel: OpenPanel,
    /// Gets the bits per second the network takes at first.
    pub start: StartShare,
}

/// Runs on the main thread. If the flag is set, the viewer may have a view of its
/// own; otherwise it has to send pictures. Every plugin has to be able to do that:
/// if the window cannot take the view, the client opens another viewer without.
pub type Watch = fn(bool, Pictures) -> Result<Box<dyn Viewer>, String>;

/// The video part of a plugin.
///
/// The other side of a call may use another plugin, so the stream is always H.264,
/// Annex B, up to the constrained high profile: no B-frames, one reference
/// picture, parameter sets in front of every keyframe, one access unit at a time,
/// and the BT.601 matrix.
#[derive(Clone, Copy)]
pub struct Video {
    pub sharing: Option<Sharing>,
    pub watch: Option<Watch>,
}
