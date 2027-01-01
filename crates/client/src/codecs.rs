//! The client knows no codec: it only calls the same one by three names, that of plugins, that
//! of the server and that of WebRTC.

use sleep_media_core::Codec as Rtc;
use sleep_plugin::stream::Codec as Plugin;
use sleep_protocol::Codec as Wire;

const VIDEO: [(Plugin, Wire, Rtc); 6] = [
    (Plugin::H264, Wire::H264, Rtc::H264),
    (Plugin::H265, Wire::H265, Rtc::H265),
    (Plugin::H266, Wire::H266, Rtc::H266),
    (Plugin::Vp8, Wire::Vp8, Rtc::Vp8),
    (Plugin::Vp9, Wire::Vp9, Rtc::Vp9),
    (Plugin::Av1, Wire::Av1, Rtc::Av1),
];

pub fn of_plugin(codec: Plugin) -> Wire {
    VIDEO[codec as usize].1
}

pub fn for_rtc(codec: Wire) -> Rtc {
    VIDEO.iter().find(|(_, wire, _)| *wire == codec).map_or(Rtc::Opus, |(.., rtc)| *rtc)
}

/// `None` if it is no video.
pub fn for_plugin(codec: Wire) -> Option<Plugin> {
    VIDEO.iter().find(|(_, wire, _)| *wire == codec).map(|(plugin, ..)| *plugin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_codec_is_in_its_place() {
        for (i, (plugin, wire, rtc)) in VIDEO.into_iter().enumerate() {
            assert_eq!(plugin as usize, i);
            assert_eq!((of_plugin(plugin), for_plugin(wire), for_rtc(wire)), (wire, Some(plugin), rtc));
        }
        assert_eq!((for_plugin(Wire::Opus), for_rtc(Wire::Opus)), (None, Rtc::Opus));
    }
}
