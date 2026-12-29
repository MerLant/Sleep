//! H.264 encoding and decoding behind one small interface.
//!
//! * macOS: VideoToolbox, on the media engine. Decoded pictures stay in GPU
//!   memory as `CVPixelBuffer`s, which GPUI draws without a copy.
//! * Windows and Linux: OpenH264 in software. This is the place to plug in
//!   `gpu-video` (Vulkan Video); it does not support macOS.
//!
//! Streams are Annex B, and use the BT.601 matrix because that is what GPUI's
//! surface shader applies.

mod annexb;
#[cfg(target_os = "macos")]
mod apple;
#[cfg(any(test, not(target_os = "macos")))]
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod software;

use std::sync::Arc;

#[cfg(target_os = "macos")]
pub use apple::{Decoder, Encoder, Picture};
#[cfg(not(target_os = "macos"))]
pub use software::{Decoder, Encoder, Picture};

#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("{call} failed with status {status}")]
    Os { call: &'static str, status: i32 },
    #[error("codec: {0}")]
    Codec(String),
    #[error("malformed frame: {0}")]
    BadFrame(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    /// Output size. Input of another size is scaled.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

/// Pixels in memory that somebody else may own.
pub type Pixels = Arc<dyn AsRef<[u8]> + Send + Sync>;

/// 8-bit BGRA pixels in memory.
#[derive(Clone)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    /// Bytes per row; may exceed `width * 4`.
    pub stride: u32,
    pub data: Pixels,
}

impl BgraFrame {
    fn check(&self) -> Result<(), VideoError> {
        let row = u64::from(self.width) * 4;
        let needed = u64::from(self.stride) * u64::from(self.height);
        if self.width == 0
            || self.height == 0
            || u64::from(self.stride) < row
            || ((*self.data).as_ref().len() as u64) < needed
        {
            return Err(VideoError::BadFrame("size does not match the pixel data"));
        }
        Ok(())
    }
}

/// What an encoder takes.
#[derive(Clone)]
pub enum Frame {
    Bgra(BgraFrame),
    /// Stays in GPU memory all the way to the encoder.
    #[cfg(target_os = "macos")]
    Native(Picture),
}

impl Frame {
    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Bgra(f) => (f.width, f.height),
            #[cfg(target_os = "macos")]
            Self::Native(p) => (p.width(), p.height()),
        }
    }
}

impl From<BgraFrame> for Frame {
    fn from(frame: BgraFrame) -> Self {
        Self::Bgra(frame)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Quadrants of distinct colours, moving slightly with `n`.
    pub fn picture(width: u32, height: u32, n: u32) -> BgraFrame {
        let mut data = vec![0; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let (left, top) = (x < width / 2, y < height / 2);
                let bgr = match (left, top) {
                    (true, true) => [30, 30, 220],
                    (false, true) => [30, 200, 30],
                    (true, false) => [220, 40, 40],
                    (false, false) => [(n * 3 % 200) as u8, 200, 200],
                };
                let i = ((y * width + x) * 4) as usize;
                data[i..i + 3].copy_from_slice(&bgr);
                data[i + 3] = 255;
            }
        }
        BgraFrame { width, height, stride: width * 4, data: Arc::new(data) }
    }

    #[cfg(target_os = "macos")]
    mod mac {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        use super::*;

        const WAIT: Duration = Duration::from_secs(5);

        fn close(a: [u8; 3], b: [u8; 3]) -> bool {
            a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 14)
        }

        #[test]
        fn hardware_round_trip_with_scaling_and_true_colours() {
            let (tx, packets) = mpsc::channel();
            let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
            let mut encoder = Encoder::new(config, move |p| drop(tx.send(p))).unwrap();
            let (tx, pictures) = mpsc::channel();
            let mut decoder = Decoder::new(move |p| drop(tx.send(p)));
            for n in 0..10 {
                encoder.encode(picture(1280, 720, n), u64::from(n) * 3000, n == 5).unwrap();
                let packet = packets.recv_timeout(WAIT).unwrap();
                assert_eq!(packet.keyframe, n == 0 || n == 5, "frame {n}");
                assert_eq!(packet.time, u64::from(n) * 3000);
                decoder.decode(&packet.data, packet.time).unwrap();
                let p = pictures.recv_timeout(WAIT).unwrap();
                assert_eq!((p.width(), p.height()), (640, 360));
                if n == 9 {
                    for (x, y, want) in [(100, 80, [220, 30, 30]), (500, 80, [30, 200, 30]), (100, 300, [40, 40, 220])]
                    {
                        let got = p.rgb_at(x, y);
                        assert!(close(got, want), "({x},{y}): {got:?} != {want:?}");
                    }
                }
            }
        }

        /// What a Windows or Linux viewer does with a Mac's stream, and back.
        #[test]
        fn interoperates_with_the_software_codec() {
            let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
            let (tx, packets) = mpsc::channel();
            let mut encoder = Encoder::new(config, move |p| drop(tx.send(p))).unwrap();
            let (tx, pictures) = mpsc::channel();
            let mut decoder = software::Decoder::new(move |p| drop(tx.send(p)));
            for n in 0..5 {
                encoder.encode(picture(640, 360, n), u64::from(n) * 3000, false).unwrap();
                let p = packets.recv_timeout(WAIT).unwrap();
                decoder.decode(&p.data, p.time).unwrap();
            }
            let p = pictures.recv_timeout(WAIT).unwrap();
            assert!(close(p.rgb_at(100, 80), [220, 30, 30]), "{:?}", p.rgb_at(100, 80));

            let (tx, packets) = mpsc::channel();
            let mut encoder = software::Encoder::new(config, move |p| drop(tx.send(p))).unwrap();
            let (tx, pictures) = mpsc::channel();
            let mut decoder = Decoder::new(move |p| drop(tx.send(p)));
            for n in 0..5 {
                encoder.encode(picture(1280, 720, n), u64::from(n) * 3000, false).unwrap();
                let p = packets.recv_timeout(WAIT).unwrap();
                decoder.decode(&p.data, p.time).unwrap();
            }
            let p = pictures.recv_timeout(WAIT).unwrap();
            assert!(close(p.rgb_at(100, 80), [220, 30, 30]), "{:?}", p.rgb_at(100, 80));
        }

        /// What the capture plugin delivers goes in without a conversion.
        #[test]
        fn native_frames_are_encoded_as_they_are() {
            let (width, height) = (640, 360);
            let native = Picture::from_bgra(&picture(width, height, 0), width, height).unwrap();
            for (out, direct) in [((width, height), true), ((320, 180), false)] {
                let config = EncoderConfig { width: out.0, height: out.1, fps: 30, bitrate: 4_000_000 };
                assert_eq!(native.is_ready_for(&config), direct);
                let (tx, packets) = mpsc::channel();
                let mut encoder = Encoder::new(config, move |p| drop(tx.send(p))).unwrap();
                let (tx, pictures) = mpsc::channel();
                let mut decoder = Decoder::new(move |p| drop(tx.send(p)));
                let mut last = None;
                for n in 0..5 {
                    encoder.encode(Frame::Native(native.clone()), n * 3000, false).unwrap();
                    let p = packets.recv_timeout(WAIT).unwrap();
                    decoder.decode(&p.data, p.time).unwrap();
                    last = Some(pictures.recv_timeout(WAIT).unwrap());
                }
                let last = last.unwrap();
                assert_eq!((last.width(), last.height()), out);
                for (x, y, want) in [(1, 1, [220, 30, 30]), (3, 1, [30, 200, 30]), (1, 3, [40, 40, 220])] {
                    let got = last.rgb_at(out.0 * x / 4, out.1 * y / 4);
                    assert!(close(got, want), "{out:?}: {got:?} != {want:?}");
                }
            }
        }

        #[test]
        fn a_delta_frame_without_a_keyframe_is_an_error() {
            let mut decoder = Decoder::new(|_| {});
            assert!(decoder.decode(&[0, 0, 0, 1, 0x41, 1, 2, 3], 0).is_err());
        }

        /// `cargo test -p sleep-media-video --release -- --ignored --nocapture`
        #[test]
        #[ignore = "benchmark"]
        fn bench_4k() {
            let (width, height) = (3840, 2160);
            let config = EncoderConfig { width, height, fps: 60, bitrate: suggested_bitrate(width, height, 60) };
            let (tx, packets) = mpsc::channel();
            let mut encoder = Encoder::new(config, move |p| drop(tx.send((Instant::now(), p)))).unwrap();
            let (tx, pictures) = mpsc::channel();
            let mut decoder = Decoder::new(move |_| {
                let _ = tx.send(Instant::now());
            });
            let frames: Vec<_> = (0..4).map(|n| picture(width, height, n * 20)).collect();

            // Paced like a live capture: latency of each stage.
            let (mut encode, mut decode) = (vec![], vec![]);
            for n in 0..180u32 {
                let frame = frames[n as usize % 4].clone();
                let start = Instant::now();
                encoder.encode(frame, u64::from(n) * 1500, false).unwrap();
                let (done, packet) = packets.recv_timeout(WAIT).unwrap();
                encode.push(done - start);
                let start = Instant::now();
                decoder.decode(&packet.data, packet.time).unwrap();
                decode.push(pictures.recv_timeout(WAIT).unwrap() - start);
            }
            for (name, mut t) in [("encode", encode), ("decode", decode)] {
                t.sort();
                println!("4K {name}: median {:?}, p95 {:?}", t[t.len() / 2], t[t.len() * 95 / 100]);
            }

            // Unpaced: sustained encoder throughput.
            let start = Instant::now();
            for n in 180..480u32 {
                encoder.encode(frames[n as usize % 4].clone(), u64::from(n) * 1500, false).unwrap();
            }
            let got = (0..300).take_while(|_| packets.recv_timeout(WAIT).is_ok()).count();
            println!("4K encode throughput: {:.0} fps", got as f64 / start.elapsed().as_secs_f64());
        }
    }
}
