//! Watches what others share on the graphics card of a Windows computer: the decoder of Media
//! Foundation and Direct3D 11. Decoded pictures stay in GPU memory until they are on the
//! screen. On other systems the plugin is empty.
#![cfg(windows)]

mod decoder;
#[path = "../../video-windows/src/gpu.rs"]
#[allow(dead_code)]
mod gpu;
pub mod view;

use sleep_plugin::stream::Codec;
use sleep_watch_common::watching::{Decoders, Watcher};

const DECODERS: Decoders = &[(Codec::H264, |native, pictures| Ok(Box::new(decoder::Viewer::new(native, pictures)?)))];

sleep_plugin::export!(|client| Ok(Box::new(Watcher::new(DECODERS, client))));
