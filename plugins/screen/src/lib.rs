//! Screen and window capture.
//!
//! * macOS: ScreenCaptureKit. The system scales the picture and converts it to
//!   what the video encoder works on; for a hardware one, the frames stay in GPU
//!   memory.
//! * Windows and Linux: `pinray`, through CPU memory.

#[cfg(target_os = "macos")]
mod apple;
#[cfg(target_os = "macos")]
use apple::{sources, start};
#[cfg(not(target_os = "macos"))]
mod portable;
#[cfg(not(target_os = "macos"))]
use portable::{sources, start};

sleep_plugin::export_screen!(sources, start);
