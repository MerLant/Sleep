//! The client knows no codec: it only translates between the plugin, protocol, and WebRTC names.

use sleep_media_core::Codec as Rtc;
use sleep_plugin::stream::Codec as Plugin;
use sleep_protocol::Codec as Wire;

pub fn of_plugin(codec: Plugin) -> Wire {
    match codec {
        Plugin::Opus => Wire::Opus,
        Plugin::H264 => Wire::H264,
        Plugin::H265 => Wire::H265,
        Plugin::H266 => Wire::H266,
        Plugin::Vp8 => Wire::Vp8,
        Plugin::Vp9 => Wire::Vp9,
        Plugin::Av1 => Wire::Av1,
    }
}

pub fn for_rtc(codec: Wire) -> Rtc {
    match codec {
        Wire::Opus => Rtc::Opus,
        Wire::H264 => Rtc::H264,
        Wire::H265 => Rtc::H265,
        Wire::H266 => Rtc::H266,
        Wire::Vp8 => Rtc::Vp8,
        Wire::Vp9 => Rtc::Vp9,
        Wire::Av1 => Rtc::Av1,
    }
}

pub fn for_plugin(codec: Wire) -> Plugin {
    match codec {
        Wire::Opus => Plugin::Opus,
        Wire::H264 => Plugin::H264,
        Wire::H265 => Plugin::H265,
        Wire::H266 => Plugin::H266,
        Wire::Vp8 => Plugin::Vp8,
        Wire::Vp9 => Plugin::Vp9,
        Wire::Av1 => Plugin::Av1,
    }
}
