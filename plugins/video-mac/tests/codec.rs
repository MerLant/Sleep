#![cfg(target_os = "macos")]

use std::ptr::NonNull;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use objc2_core_foundation::CFRetained;
use objc2_core_video::*;
use openh264_plugin::Frame;
use sleep_plugin::events::Listener;
use sleep_plugin::ui::{self, Picture};
use sleep_video_common::encoding::{Encoder, EncoderConfig, OnPacket, suggested_bitrate};
use sleep_watch_common::watching::{Pictures, Viewer};

use sleep_plugin_video_mac::{codec, toolbox};

/// The plugin that watches, to check that the two understand each other. Two libraries
/// that export the same symbol cannot be linked together, hence its source.
#[path = "../../watch-mac/src/decoder.rs"]
mod decoder;
#[path = "../../watch-mac/src/view.rs"]
mod view;

/// The same with the codec that other systems use.
#[path = "../../video-portable/src/codec.rs"]
mod openh264_plugin;
#[path = "../../watch-portable/src/decoder.rs"]
mod openh264_viewer;

const WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
enum Codec {
    Hardware,
    Software,
}
use Codec::{Hardware, Software};

struct Packet {
    time: u64,
    keyframe: bool,
    data: Vec<u8>,
}

type Encode = Box<dyn FnMut(&Frame, u64, bool)>;

impl Codec {
    fn encoder(self, config: EncoderConfig) -> (Encode, mpsc::Receiver<Packet>) {
        let (tx, packets) = mpsc::channel();
        let on_packet: OnPacket =
            Box::new(move |time, keyframe, data| drop(tx.send(Packet { time, keyframe, data: data.into() })));
        let encode: Encode = match self {
            Hardware => {
                let mut encoder = codec::Encoder::new(config, on_packet).unwrap();
                Box::new(move |frame, time, keyframe| encoder.encode(&upload(frame), time, keyframe).unwrap())
            }
            Software => {
                let mut encoder = openh264_plugin::Encoder::new(config, on_packet).unwrap();
                Box::new(move |frame, time, keyframe| encoder.encode(frame, time, keyframe).unwrap())
            }
        };
        (encode, packets)
    }

    /// A viewer without a view.
    fn viewer(self) -> (Box<dyn Viewer>, mpsc::Receiver<Picture>) {
        let (tx, got) = mpsc::channel();
        // It lives as long as the test.
        let listener = Box::leak(Box::new(Listener::new(move |p: Picture| drop(tx.send(p)))));
        let pictures = Pictures::new(ui::Pictures::new(listener.events()), |_, _| {});
        let viewer: Box<dyn Viewer> = match self {
            Hardware => Box::new(decoder::Viewer::new(false, pictures).unwrap()),
            Software => Box::new(openh264_viewer::Viewer::new(pictures).unwrap()),
        };
        (viewer, got)
    }
}

/// A copy in a pixel buffer.
fn upload(frame: &Frame) -> codec::Frame {
    let buffer = buffer(frame.width, frame.height, kCVPixelFormatType_32BGRA);
    // SAFETY: rows are copied within both buffers, while ours is locked.
    unsafe {
        assert_eq!(CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0)), 0);
        let (to, stride) = (CVPixelBufferGetBaseAddress(&buffer).cast::<u8>(), CVPixelBufferGetBytesPerRow(&buffer));
        for (n, row) in frame.data.chunks(frame.stride as usize).enumerate() {
            std::ptr::copy_nonoverlapping(row.as_ptr(), to.add(n * stride), frame.width as usize * 4);
        }
        CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
    }
    codec::Frame(buffer)
}

fn buffer(width: u32, height: u32, format: u32) -> CFRetained<CVPixelBuffer> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: plain FFI; a successful create returns a +1 reference.
    unsafe {
        let status = CVPixelBufferCreate(None, width as usize, height as usize, format, None, NonNull::from(&mut raw));
        assert_eq!(status, 0);
        CFRetained::from_raw(NonNull::new(raw).unwrap())
    }
}

fn frame(width: u32, height: u32, data: Vec<u8>) -> Frame {
    Frame { width, height, stride: width * 4, data: Arc::new(data) }
}

/// Quadrants of distinct colours, moving slightly with `n`.
fn picture(width: u32, height: u32, n: u32) -> Frame {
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
    frame(width, height, data)
}

fn rgb_at(p: &Picture, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * p.width + x) * 4) as usize;
    [p.data[i + 2], p.data[i + 1], p.data[i]]
}

fn check_colours(p: &Picture) {
    let (width, height) = (p.width, p.height);
    for (x, y, want) in [(1, 1, [220, 30, 30]), (3, 1, [30, 200, 30]), (1, 3, [40, 40, 220])] {
        let got = rgb_at(p, width * x / 4, height * y / 4);
        let close = got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 14);
        assert!(close, "{width}x{height} at {x}/4, {y}/4: {got:?} != {want:?}");
    }
}

#[test]
fn hardware_round_trip_with_scaling_and_true_colours() {
    let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
    let (mut encode, packets) = Hardware.encoder(config);
    let (mut viewer, pictures) = Hardware.viewer();
    for n in 0..10 {
        encode(&picture(1280, 720, n), u64::from(n) * 3000, n == 5);
        let packet = packets.recv_timeout(WAIT).unwrap();
        assert_eq!(packet.keyframe, n == 0 || n == 5, "frame {n}");
        assert_eq!(packet.time, u64::from(n) * 3000);
        viewer.decode(&packet.data, packet.time).unwrap();
        let p = pictures.recv_timeout(WAIT).unwrap();
        assert_eq!((p.width, p.height), (640, 360));
        if n == 9 {
            check_colours(&p);
        }
    }
}

/// What a viewer without the plugin does with this stream, and back.
#[test]
fn interoperates_with_the_software_codec() {
    let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
    for (from, to) in [(Hardware, Software), (Software, Hardware)] {
        let (mut encode, packets) = from.encoder(config);
        let (mut viewer, pictures) = to.viewer();
        for n in 0..5 {
            encode(&picture(1280, 720, n), u64::from(n) * 3000, false);
            let p = packets.recv_timeout(WAIT).unwrap();
            viewer.decode(&p.data, p.time).unwrap();
        }
        check_colours(&pictures.recv_timeout(WAIT).unwrap());
    }
}

/// A white block on green, further to the right with every picture.
#[test]
fn motion_survives_every_pair_of_codecs() {
    const GREEN: [u8; 4] = [60, 180, 60, 255];
    let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 3_000_000 };
    let is_block = |n: u32, x: u32| (n * 8..n * 8 + 80).contains(&x);
    for (from, to) in [(Hardware, Hardware), (Hardware, Software), (Software, Hardware)] {
        let (mut encode, packets) = from.encoder(config);
        let (mut viewer, pictures) = to.viewer();
        for n in 0..30 {
            let row: Vec<u8> = (0..640).flat_map(|x| if is_block(n, x) { [255; 4] } else { GREEN }).collect();
            let rows = [GREEN.repeat(640 * 120), row.repeat(120), GREEN.repeat(640 * 120)].concat();
            encode(&frame(640, 360, rows), u64::from(n) * 3000, false);
            let p = packets.recv_timeout(WAIT).unwrap();
            viewer.decode(&p.data, p.time).unwrap();
            let got = pictures.recv_timeout(WAIT).unwrap();
            let wrong = (0..640).filter(|x| (rgb_at(&got, *x, 180)[0] > 150) != is_block(n, *x)).count();
            assert!(wrong <= 4, "{from:?} to {to:?}, picture {n}: {wrong} columns");
        }
    }
}

/// Pixel buffers go in, at the size of the stream and at another one.
#[test]
fn captured_frames_are_encoded() {
    // NV12 with the BT.601 matrix, like what the system delivers.
    let captured = buffer(640, 360, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
    let source = upload(&picture(640, 360, 0));
    // SAFETY: live buffers of the same size.
    assert_eq!(unsafe { toolbox::converter().unwrap().transfer_image(&source.0, &captured) }, 0);
    let captured = codec::Frame(captured);
    for (width, height, as_it_is) in [(640, 360, true), (320, 180, false)] {
        let config = EncoderConfig { width, height, fps: 30, bitrate: 4_000_000 };
        assert_eq!(codec::is_ready(&captured.0, &config), as_it_is);
        let (tx, packets) = mpsc::channel();
        let on_packet = move |_, _, data: &[u8]| drop(tx.send(data.to_vec()));
        let mut encoder = codec::Encoder::new(config, Box::new(on_packet)).unwrap();
        let (mut viewer, pictures) = Hardware.viewer();
        for n in 0..5 {
            encoder.encode(&captured, n * 3000, false).unwrap();
            viewer.decode(&packets.recv_timeout(WAIT).unwrap(), n * 3000).unwrap();
            let last = pictures.recv_timeout(WAIT).unwrap();
            assert_eq!((last.width, last.height), (width, height));
            if n == 4 {
                check_colours(&last);
            }
        }
    }
}

#[test]
fn a_delta_frame_without_a_keyframe_is_an_error() {
    let mut viewer = Hardware.viewer().0;
    assert!(viewer.decode(&[0, 0, 0, 1, 0x41, 1, 2, 3], 0).is_err());
}

/// Blocks of random colours: never enough bits.
fn noise(width: u32, height: u32) -> Vec<codec::Frame> {
    let picture = |n: u32| {
        let block = |x: u32, y: u32| (n * 7919 + (y / 8) * 1009 + x / 8 + 1).wrapping_mul(2_654_435_761).to_be_bytes();
        let pixels = (0..width * height).flat_map(|i| {
            let [r, g, b, _] = block(i % width, i / width);
            [r, g, b, 255]
        });
        upload(&frame(width, height, pixels.collect()))
    };
    (0..8).map(picture).collect()
}

/// Fewer frames have to be better ones: about as many bits as before in all.
#[test]
fn skipped_frames_leave_their_bits_to_the_others() {
    let config = EncoderConfig { width: 1280, height: 720, fps: 60, bitrate: 6_000_000 };
    let (tx, packets) = mpsc::channel();
    let on_packet = move |time, _, data: &[u8]| tx.send((time, data.len())).unwrap_or_default();
    let mut encoder = codec::Encoder::new(config, Box::new(on_packet)).unwrap();
    let frames = noise(1280, 720);
    let mut time = 0;
    for fps in [60, 30, 15] {
        encoder.set_rate(config.bitrate, fps);
        // The first two seconds are for the encoder to settle.
        let settled = time + 2 * 90_000;
        let mut sizes = vec![];
        for n in 0..fps * 5 {
            encoder.encode(&frames[n as usize % 8], time, false).unwrap();
            time += u64::from(90_000 / fps);
            // It may leave out a frame.
            sizes.extend(packets.recv_timeout(Duration::from_millis(40)));
        }
        sizes.retain(|(at, _)| *at >= settled);
        let rate = sizes.iter().map(|(_, size)| size * 8).sum::<usize>() / 3;
        println!("{fps} fps: {} kbit/s, {} frames", rate / 1000, sizes.len());
        assert!((3_000_000..9_000_000).contains(&rate), "{fps} fps: {rate} bit/s");
    }
}

/// `cargo test -p sleep-plugin-video-mac --release -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_4k() {
    let (width, height) = (3840, 2160);
    let config = EncoderConfig { width, height, fps: 60, bitrate: suggested_bitrate(width, height, 60) };
    let (tx, packets) = mpsc::channel();
    let on_packet = move |time, _, data: &[u8]| drop(tx.send((Instant::now(), time, data.to_vec())));
    let mut encoder = codec::Encoder::new(config, Box::new(on_packet)).unwrap();
    let (mut viewer, pictures) = Hardware.viewer();
    let frames: Vec<_> = (0..4).map(|n| upload(&picture(width, height, n * 20))).collect();

    // Paced like a live capture: latency of each stage.
    let (mut encode, mut decode) = (vec![], vec![]);
    for n in 0..180u32 {
        let start = Instant::now();
        encoder.encode(&frames[n as usize % 4], u64::from(n) * 1500, false).unwrap();
        let (done, time, data) = packets.recv_timeout(WAIT).unwrap();
        encode.push(done - start);
        let start = Instant::now();
        viewer.decode(&data, time).unwrap();
        pictures.recv_timeout(WAIT).unwrap();
        decode.push(start.elapsed());
    }
    for (name, mut t) in [("encode", encode), ("decode", decode)] {
        t.sort();
        println!("4K {name}: median {:?}, p95 {:?}", t[t.len() / 2], t[t.len() * 95 / 100]);
    }

    // Unpaced: sustained encoder throughput.
    let start = Instant::now();
    for n in 180..480u32 {
        encoder.encode(&frames[n as usize % 4], u64::from(n) * 1500, false).unwrap();
    }
    let got = (0..300).take_while(|_| packets.recv_timeout(WAIT).is_ok()).count();
    println!("4K encode throughput: {:.0} fps", got as f64 / start.elapsed().as_secs_f64());
}
