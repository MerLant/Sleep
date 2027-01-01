//! Helps to write plugins. The client does not use it, and it is no part of the
//! interface between the two: every plugin has a copy of its own, and these may differ.
//!
//! Sharing a screen is all here: [`panel`] lets the user choose, [`showing`] captures it
//! and sends it to the room, with [`programs`] for the sound and [`encoding`] for the
//! picture. A plugin brings the [capture](capture::Start) and the
//! [encoder](encoding::Encoder).
//!
//! So is watching what others share: [`watching`] has the button, the picture in the middle
//! of the window and its volume. A plugin brings the [viewer](watching::Viewer).

pub mod annexb;
pub mod capture;
pub mod clock;
pub mod encoding;
pub mod loudness;
pub mod panel;
pub mod programs;
pub mod showing;
#[cfg(test)]
mod testing;
pub mod watching;

pub use sleep_dsp::{filter, soft_clip};

/// A panic becomes an error.
fn attempt<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| Err("паника в плагине".into()))
}
