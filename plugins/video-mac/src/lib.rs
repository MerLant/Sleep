//! Shows screens on the media engine of a Mac: ScreenCaptureKit, VideoToolbox and
//! a view of its own. Captured frames and decoded pictures stay in GPU memory, all
//! the way to the screen. On other systems the plugin is empty.
#![cfg(target_os = "macos")]

mod capture;
mod codec;
#[cfg(test)]
mod tests;
mod view;

use sleep_plugin::video::{Sharing, Video};

sleep_plugin::export! {
    video: Some(Video {
        sharing: Some(Sharing { sources: capture::sources, start: capture::start }),
        watch: Some(|native, pictures| Ok(Box::new(codec::Viewer::new(native, pictures)?))),
    }),
}
