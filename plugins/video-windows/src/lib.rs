//! Shares the screen on the graphics card of a Windows computer:
//! Windows.Graphics.Capture, Direct3D 11 and the encoders of Media Foundation, which
//! are NVENC, AMF or Quick Sync underneath. Captured frames stay in GPU memory
//! until they are encoded.
//! Captures the sound of programs, too. On other systems the plugin is empty.
#![cfg(windows)]

mod capture;
mod encoder;
mod gpu;
mod preview;
mod sound;
#[cfg(test)]
mod tests;

// The plugin that watches, to check that the two understand each other.
#[cfg(test)]
#[path = "../../watch-windows/src/decoder.rs"]
mod decoder;
#[cfg(test)]
#[path = "../../watch-windows/src/view.rs"]
mod view;

use sleep_plugin::stream::Codec;
use sleep_plugin_kit::panel::{Offer, RATES, SIZES, SharePage};
use sleep_plugin_kit::programs::Sound;

const SOUND: Option<Sound> = Some(Sound { apps: sound::apps, within: sound::within, start: sound::start });
const OFFER: Offer = Offer {
    sources: capture::sources,
    start: capture::start,
    codec: Codec::H264,
    sound: SOUND,
    sizes: SIZES,
    rates: RATES,
    options: &[],
};

sleep_plugin::export!(|client| Ok(Box::new(SharePage::new(OFFER, client))));
