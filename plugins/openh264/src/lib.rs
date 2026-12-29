//! H.264 in software, through OpenH264. Works everywhere, takes and gives
//! pixels in memory; realistic up to about 1080p30.

mod codec;

sleep_plugin::export_codec!(codec::CODEC);

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use sleep_media_video::{Codec, Decoder, Encoder, EncoderConfig, Frame, Output};

    #[test]
    fn round_trip_with_scaling_and_true_colours() {
        // SAFETY: a description that lives forever.
        let codec = Codec::from_raw("openh264", unsafe { &*super::sleep_plugin_codec() }).unwrap();
        // Left half red, right half blue, with a gap after each row.
        let row: Vec<u8> = (0..1280)
            .flat_map(|x| if x < 640 { [30, 30, 220, 255] } else { [220, 40, 40, 255] })
            .chain([9; 64])
            .collect();
        let frame = Frame::bgra(1280, 720, 1280 * 4 + 64, row.repeat(720)).unwrap();
        let (tx, packets) = mpsc::channel();
        let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
        let mut encoder = Encoder::new(codec, config, move |p| drop(tx.send(p))).unwrap();
        let (tx, pictures) = mpsc::channel();
        let mut decoder = Decoder::new(codec, None, move |p| drop(tx.send(p))).unwrap();
        for n in 0..5 {
            encoder.encode(&frame, n * 3000, n == 3).unwrap();
            let packet = packets.try_recv().unwrap();
            assert_eq!((packet.time, packet.keyframe), (n * 3000, n == 0 || n == 3));
            decoder.decode(&packet.data, packet.time).unwrap();
        }
        let Some(Output::Picture(last)) = pictures.try_iter().last() else { panic!("no picture") };
        assert_eq!(last.size(), (640, 360));
        for (x, want) in [(100, [30, 30, 220]), (500, [220, 40, 40])] {
            let at = (100 * 640 + x) * 4;
            let got = &last.pixels().unwrap()[at..at + 3];
            assert!(got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 14), "{x}: {got:?} != {want:?}");
        }
    }
}
