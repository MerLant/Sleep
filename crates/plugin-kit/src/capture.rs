//! What can be shown, and what a plugin has to bring to show it.

use std::any::Any;
use std::collections::BTreeMap;

use sleep_plugin::ui::Image;

pub use crate::showing::Sink;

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
    /// With the `id` of the [`App`](crate::programs::App) it belongs to, if that is known.
    Window(Option<String>),
}

/// The largest width and height of a [picture](Source::picture).
pub const PREVIEW: (u32, u32) = (416, 234);

/// What the user has chosen on the [page](crate::panel). The stream fits into the limits,
/// keeps the proportions, and has even sides.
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
    /// Whatever else the page has to tell the capture, by names of the plugin's own.
    pub options: BTreeMap<String, String>,
}

/// Captures and encodes until it is dropped; [`Encoding`](crate::encoding::Encoding) does
/// most of the work. Starts with a keyframe. Several may exist at once.
pub type Capture = Box<dyn Any + Send>;

/// Runs on a thread of its own, may be slow and may ask the user for permission.
pub type Start = fn(Request, Sink) -> Result<Capture, String>;
