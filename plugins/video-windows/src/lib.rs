//! Shows screens on the graphics card of a Windows computer:
//! Windows.Graphics.Capture, Direct3D 11 and the codecs of Media Foundation, which
//! are NVENC, AMF or Quick Sync underneath. Captured frames stay in GPU memory
//! until they are encoded, and decoded pictures until they are on the screen. On
//! other systems the plugin is empty.
#![cfg(windows)]

mod capture;
mod decoder;
mod encoder;
mod gpu;
#[cfg(test)]
mod tests;
mod view;

use sleep_plugin::video::{Sharing, Video};

sleep_plugin::export! {
    video: Some(Video {
        sharing: Some(Sharing { sources: capture::sources, start: capture::start }),
        watch: Some(|native, pictures| Ok(Box::new(decoder::Viewer::new(native, pictures)?))),
    }),
}
