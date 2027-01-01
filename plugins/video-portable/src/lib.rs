//! Shares the screen on any system, through CPU memory: `pinray` captures, OpenH264
//! encodes. Realistic up to about 1080p30. Captures the sound of
//! programs on Linux; other systems have plugins of their own for that.

mod capture;
mod codec;
// The plugin that watches, to check that the two understand each other.
#[cfg(test)]
#[path = "../../watch-portable/src/decoder.rs"]
mod decoder;
#[cfg(target_os = "linux")]
mod sound;

use sleep_plugin::stream::Codec;
use sleep_plugin_kit::panel::{Offer, RATES, SIZES, SharePage};
use sleep_plugin_kit::programs::Sound;

#[cfg(target_os = "linux")]
const SOUND: Option<Sound> = Some(Sound { apps: sound::apps, within: |_| vec![], start: sound::start });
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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, mpsc};

    use sleep_plugin::events::Listener;
    use sleep_plugin::ui::{self, Picture};
    use sleep_plugin_kit::encoding::{Encoder as _, EncoderConfig};
    use sleep_plugin_kit::watching::{Pictures, Viewer as _};

    use super::codec::{Encoder, Frame};
    use super::decoder;

    #[test]
    fn round_trip_with_scaling_and_true_colours() {
        // Left half red, right half blue, with a gap after each row.
        let row: Vec<u8> = (0..1280)
            .flat_map(|x| if x < 640 { [30, 30, 220, 255] } else { [220, 40, 40, 255] })
            .chain([9; 64])
            .collect();
        let frame = Frame { width: 1280, height: 720, stride: 1280 * 4 + 64, data: Arc::new(row.repeat(720)) };
        let (tx, packets) = mpsc::channel();
        let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
        let on_packet = move |time, keyframe, data: &[u8]| drop(tx.send((time, keyframe, data.to_vec())));
        let mut encoder = Encoder::new(config, Box::new(on_packet)).unwrap();
        let (tx, pictures) = mpsc::channel();
        let listener = Listener::new(move |p: Picture| drop(tx.send(p)));
        let mut viewer = decoder::Viewer::new(Pictures::new(ui::Pictures::new(listener.events()), |_, _| {})).unwrap();
        for n in 0..5 {
            encoder.encode(&frame, n * 3000, n == 3).unwrap();
            let (time, keyframe, data) = packets.try_recv().unwrap();
            assert_eq!((time, keyframe), (n * 3000, n == 0 || n == 3));
            viewer.decode(&data, time).unwrap();
        }
        let last = pictures.try_iter().last().expect("a picture");
        assert_eq!((last.width, last.height), (640, 360));
        for (x, want) in [(100, [30, 30, 220]), (500, [220, 40, 40])] {
            let at = (100 * 640 + x) * 4;
            let got = &last.data[at..at + 3];
            assert!(got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 14), "{x}: {got:?} != {want:?}");
        }
        let short = Frame { height: 721, ..frame };
        assert!(encoder.encode(&short, 0, false).is_err());
    }
}
