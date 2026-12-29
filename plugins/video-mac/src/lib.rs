//! Shows screens on the media engine of a Mac: ScreenCaptureKit, VideoToolbox and
//! a view of its own. Captured frames and decoded pictures stay in GPU memory, all
//! the way to the screen. Captures the sound of programs, too. On other systems the
//! plugin is empty.
#![cfg(target_os = "macos")]

mod capture;
mod codec;
mod sound;
#[cfg(test)]
mod tests;
mod view;

use sleep_plugin::sound::Sound;
use sleep_plugin::video::Video;
use sleep_plugin::{Control, Param};
use sleep_plugin_kit::panel::{Offer, RATES, SIZES, SharePage};

const SOUND: Option<Sound> = Some(Sound { apps: sound::apps, within: |_| vec![], start: sound::start });

const CURSOR: Param =
    Param { id: "cursor", name: "Показывать курсор", initial: 1.0, control: Control::Switch };
const OFFER: Offer = Offer { sources: capture::sources, sound: SOUND, sizes: SIZES, rates: RATES, options: &[CURSOR] };

sleep_plugin::export! {
    video: Some(Video {
        share: Some(capture::start),
        watch: Some(|native, pictures| Ok(Box::new(codec::Viewer::new(native, pictures)?))),
    }),
    sound: SOUND,
    ui: Some(|setup| SharePage::open(OFFER, setup)),
}
