//! Shares the screen on any system, through CPU memory: `pinray` captures, OpenH264
//! encodes. Realistic up to about 1080p30. Captures the sound of
//! programs on Linux; other systems have plugins of their own for that.

mod capture;
pub mod codec;
/// Used on Linux only, but the same everywhere.
pub mod links;
#[cfg(target_os = "linux")]
mod sound;

use sleep_plugin::stream::Codec;
use sleep_plugin_kit::panel::{Offer, RATES, SIZES, SharePage};
use sleep_plugin_kit::programs::Sound;

#[cfg(target_os = "linux")]
const SOUND: Option<Sound> = Some(Sound {
    node: &sleep_video_audio::node("portable_sound"),
    apps: sound::apps,
    listen: |failed| sleep_video_audio::Sources { within: |_| vec![], start: sound::start }.listen(failed),
});
#[cfg(not(target_os = "linux"))]
const SOUND: Option<Sound> = None;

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
