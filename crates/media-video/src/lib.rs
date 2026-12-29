//! Screen capture, and H.264 encoding and decoding, behind one small interface.
//!
//! All of it is done by plugins, which bring a [`capture`], an encoder, a decoder
//! or several of them through `sleep_plugin.h`; without them there is no video.
//!
//! A decoder draws its pictures itself, in a [`View`] that is part of the
//! client's window, or hands them over in memory where that is not possible.
//!
//! Streams are Annex B, and use the BT.601 matrix.

pub mod capture;
mod codec;
mod frame;

use std::sync::Arc;

pub use codec::{Codec, Decoder, Encoder, Output, View};
pub use frame::Frame;
pub use sleep_plugin::codec::EncoderConfig;

#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("codec: {0}")]
    Codec(String),
    #[error("malformed frame: {0}")]
    BadFrame(&'static str),
}

/// What a plugin says when it fails.
impl From<String> for VideoError {
    fn from(message: String) -> Self {
        Self::Codec(message)
    }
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
