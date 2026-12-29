//! Shows screens on the media engine of a Mac: ScreenCaptureKit, VideoToolbox and
//! a view of its own. Captured frames and decoded pictures stay in GPU memory, all
//! the way to the screen. Captures the sound of programs, too. On other systems the
//! plugin is empty.
#![cfg(target_os = "macos")]

mod capture;
mod codec;
mod panel;
mod sound;
#[cfg(test)]
mod tests;
mod view;

use sleep_plugin::sound::Sound;
use sleep_plugin::video::{Sharing, Video};

const SOUND: Option<Sound> = Some(Sound { apps: sound::apps, within: |_| vec![], start: sound::start });

sleep_plugin::export! {
    video: Some(Video {
        sharing: Some(Sharing { panel: panel::open, start: capture::start }),
        watch: Some(|native, pictures| Ok(Box::new(codec::Viewer::new(native, pictures)?))),
    }),
    sound: SOUND,
}
