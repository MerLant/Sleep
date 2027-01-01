//! Shares the screen on the media engine of a Mac: ScreenCaptureKit and VideoToolbox.
//! Captured frames stay in GPU memory. Captures the sound of programs, too. On other systems
//! the plugin is empty.
#![cfg(target_os = "macos")]

mod capture;
mod codec;
mod sound;
#[cfg(test)]
mod tests;
mod toolbox;

// The plugin that watches, to check that the two understand each other.
#[cfg(test)]
#[path = "../../watch-mac/src/decoder.rs"]
mod decoder;
#[cfg(test)]
#[path = "../../watch-mac/src/view.rs"]
mod view;

use sleep_plugin::sound::{Control, Param};
use sleep_plugin::stream::Codec;
use sleep_plugin_kit::panel::{Offer, RATES, SIZES, SharePage};
use sleep_plugin_kit::programs::Sound;

const SOUND: Option<Sound> = Some(Sound { apps: sound::apps, within: |_| vec![], start: sound::start });

const CURSOR: Param =
    Param { id: "cursor", name: "Показывать курсор", initial: 1.0, control: Control::Switch };
const OFFER: Offer = Offer {
    sources: capture::sources,
    start: capture::start,
    codec: Codec::H264,
    sound: SOUND,
    sizes: SIZES,
    rates: RATES,
    options: &[CURSOR],
};

sleep_plugin::export!(|client| Ok(Box::new(SharePage::new(OFFER, client))));
