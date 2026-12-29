//! H.264 on the media engine of a Mac. Captured frames and decoded pictures
//! stay in GPU memory, all the way to the screen. On other systems the plugin
//! is empty.
#![cfg(target_os = "macos")]

mod annexb;
mod apple;
#[cfg(test)]
mod tests;
mod view;

use sleep_plugin::codec::Codec;
use sleep_plugin::screen::{BGRA, PIXEL_BUFFER};

sleep_plugin::export_codec!(Codec {
    formats: &[PIXEL_BUFFER, BGRA],
    encoder: Some(|config, packets| Ok(Box::new(apple::Encoder::new(config, packets)?))),
    decoder: Some(|view, pictures| Ok(Box::new(apple::Decoder::new(view, pictures)?))),
    view: Some(|| Ok(Box::new(view::View::new()))),
});
