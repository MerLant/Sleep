//! Helps to write plugins. The client does not use it, and it is no part of the
//! interface between the two: every plugin has a copy of its own, and these may differ.
//!
//! Nodes for devices, and for whatever else has a clock of its own, have [`flow`].
//!
//! Sharing a screen is all here: [`panel`] lets the user choose, [`showing`] captures it
//! and sends it to the room, with [`encoding`]; the sound of [`programs`] is a node. A plugin brings the [capture](capture::Start) and the
//! [encoder](encoding::Encoder).
//!
//! So is watching what others share: [`watching`] has the button, the picture in the middle
//! of the window. A plugin brings the [viewer](watching::Viewer).

pub mod annexb;
pub mod capture;
pub mod clock;
pub mod encoding;
pub mod flow;
pub mod loudness;
pub mod pace;
pub mod panel;
pub mod programs;
pub mod showing;
pub mod watching;

pub use sleep_dsp::{filter, soft_clip};

/// A panic becomes an error.
fn attempt<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| Err("паника в плагине".into()))
}
