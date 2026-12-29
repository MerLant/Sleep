//! Shows screens on any system, through CPU memory: `pinray` captures, OpenH264
//! encodes and decodes. Realistic up to about 1080p30. Captures the sound of
//! programs on Linux; other systems have plugins of their own for that.

mod capture;
mod codec;
#[cfg(target_os = "linux")]
mod sound;

use sleep_plugin::sound::Sound;
use sleep_plugin::video::{Sharing, Video};
use sleep_plugin_kit::panel::{Basics, Offer, RATES, SIZES};

#[cfg(target_os = "linux")]
const SOUND: Option<Sound> = Some(Sound { apps: sound::apps, within: |_| vec![], start: sound::start });
#[cfg(not(target_os = "linux"))]
const SOUND: Option<Sound> = None;

const OFFER: Offer = Offer { sources: capture::sources, sound: SOUND, sizes: SIZES, rates: RATES };

sleep_plugin::export! {
    video: Some(Video {
        sharing: Some(Sharing { panel: |values, shown| Ok(Box::new(Basics::open(OFFER, values, shown))), start: capture::start }),
        // The client draws the pictures.
        watch: Some(|_, pictures| Ok(Box::new(codec::Viewer::new(pictures)?))),
    }),
    sound: SOUND,
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, mpsc};

    use sleep_media_video::{Shown, Watcher};
    use sleep_plugin::loader::Plugin;
    use sleep_plugin_kit::sharing::{Encoder as _, EncoderConfig};

    use super::codec::{Encoder, Frame};

    #[test]
    fn round_trip_with_scaling_and_true_colours() {
        let watcher =
            Watcher::of(Plugin::new(Path::new("video-portable"), *super::SLEEP_PLUGIN.exports).unwrap()).unwrap();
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
        let mut viewer = watcher.open(true, move |p| drop(tx.send(p))).unwrap();
        assert!(viewer.view().is_none());
        for n in 0..5 {
            encoder.encode(&frame, n * 3000, n == 3).unwrap();
            let (time, keyframe, data) = packets.try_recv().unwrap();
            assert_eq!((time, keyframe), (n * 3000, n == 0 || n == 3));
            viewer.decode(&data, time).unwrap();
        }
        let Some(Shown::Picture(last)) = pictures.try_iter().last() else { panic!("no picture") };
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
