//! H.264 encoding and decoding behind one small interface.
//!
//! The codecs themselves are plugins, which bring an encoder, a decoder or both
//! through `sleep_codec.h`; without one there is no video.
//!
//! A decoder draws its pictures itself, in a [`View`] that is part of the
//! client's window, or hands them over in memory where that is not possible.
//!
//! Streams are Annex B, and use the BT.601 matrix.

mod frame;
mod host;

use std::sync::Arc;

pub use frame::Frame;
pub use host::{Codec, Decoder, Encoder, Output, View, load_plugin};
pub use sleep_plugin::codec::EncoderConfig;

#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("codec: {0}")]
    Codec(String),
    #[error("malformed frame: {0}")]
    BadFrame(&'static str),
}

#[derive(Debug, Clone)]
pub struct Packet {
    /// 90 kHz clock, as passed to `encode`.
    pub time: u64,
    pub keyframe: bool,
    pub data: Arc<[u8]>,
}

/// Bits per second that keep screen text readable at this size and rate.
pub fn suggested_bitrate(width: u32, height: u32, fps: u32) -> u32 {
    let pixels = u64::from(width) * u64::from(height) * u64::from(fps);
    // 0.06 bit per pixel: 7.5 Mbit/s at 1080p60, 30 Mbit/s at 4K60.
    (pixels * 6 / 100).clamp(1_000_000, 40_000_000) as u32
}
