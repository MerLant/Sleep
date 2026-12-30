//! Shows screens on the graphics card of a Windows computer:
//! Windows.Graphics.Capture, Direct3D 11 and the codecs of Media Foundation, which
//! are NVENC, AMF or Quick Sync underneath. Captured frames stay in GPU memory
//! until they are encoded, and decoded pictures until they are on the screen.
//! Captures the sound of programs, too. On other systems the plugin is empty.
#![cfg(windows)]

mod capture;
mod decoder;
mod encoder;
mod gpu;
mod preview;
mod sound;
#[cfg(test)]
mod tests;
mod view;

use sleep_plugin_kit::panel::{Offer, RATES, SIZES, SharePage};
use sleep_plugin_kit::programs::Sound;

const SOUND: Option<Sound> = Some(Sound { apps: sound::apps, within: sound::within, start: sound::start });
const OFFER: Offer =
    Offer { sources: capture::sources, start: capture::start, sound: SOUND, sizes: SIZES, rates: RATES, options: &[] };

sleep_plugin::export!(|client| {
    client.stream().watch(|native, pictures| Ok(Box::new(decoder::Viewer::new(native, pictures)?)));
    Ok(Box::new(SharePage::new(OFFER, client)))
});
