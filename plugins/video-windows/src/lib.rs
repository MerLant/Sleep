//! Shares the screen on the graphics card of a Windows computer:
//! Windows.Graphics.Capture, Direct3D 11 and the encoders of Media Foundation, which
//! are NVENC, AMF or Quick Sync underneath. Captured frames stay in GPU memory
//! until they are encoded.
//! Captures the sound of programs, too. On other systems the plugin is empty.
#![cfg(windows)]

mod capture;
pub mod encoder;
pub mod gpu;
pub mod mix;
pub mod preview;
pub mod processes;
mod sound;

use sleep_plugin::stream::Codec;
use sleep_plugin_kit::panel::{Offer, RATES, SIZES, SharePage};
use sleep_plugin_kit::programs::Sound;

const SOUND: Option<Sound> = Some(Sound {
    node: &sleep_video_audio::node("windows_sound"),
    apps: sound::apps,
    listen: |failed| sleep_video_audio::Sources { within: sound::within, start: sound::start }.listen(failed),
});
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
