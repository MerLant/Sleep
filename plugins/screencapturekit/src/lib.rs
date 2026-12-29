//! Screen and window capture on macOS, through ScreenCaptureKit. The system
//! scales the picture and converts it to what the video encoder works on; for a
//! hardware one, the frames stay in GPU memory. On other systems the plugin is
//! empty.
#![cfg(target_os = "macos")]

mod capture;

sleep_plugin::export_screen!(capture::sources, capture::start);
