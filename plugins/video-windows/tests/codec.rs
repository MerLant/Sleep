#![cfg(windows)]

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use openh264_plugin::Frame;
use sleep_plugin::events::Listener;
use sleep_plugin::ui::{self, Image, Picture};
use sleep_video_common::encoding::{Encoder, EncoderConfig, OnPacket, suggested_bitrate};
use sleep_watch_common::watching::{Pictures, Viewer};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

use sleep_plugin_video_windows::gpu::{Gpu, Usage, from_system, to_system};
use sleep_plugin_video_windows::{encoder, preview};

/// The plugin that watches, to check that the two understand each other. Two libraries
/// that export the same symbol cannot be linked together, hence its source.
#[path = "../../watch-windows/src/decoder.rs"]
mod decoder;
#[path = "../src/gpu.rs"]
#[allow(dead_code)]
mod gpu;
#[path = "../../watch-windows/src/view.rs"]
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
                let gpu = Gpu::open().unwrap();
                let mut encoder = encoder::Encoder::new(gpu.clone(), config, on_packet).unwrap();
                Box::new(move |frame, time, keyframe| encoder.encode(&upload(&gpu, frame), time, keyframe).unwrap())
            }
            Software => {
                let mut encoder = openh264_plugin::Encoder::new(config, on_packet).unwrap();
                Box::new(move |frame, time, keyframe| encoder.encode(frame, time, keyframe).unwrap())
            }
        };
        (encode, packets)
    }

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

/// A copy in GPU memory.
fn upload(gpu: &Gpu, frame: &Frame) -> encoder::Frame {
    let size = (frame.width, frame.height);
    let texture = gpu.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, Usage::Target, Some(&frame.data)).unwrap();
    encoder::Frame { texture, size, _owner: None }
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
    // The second height is no multiple of 16: the codec adds rows.
    for (width, height) in [(640, 360), (1920, 1080), (854, 480)] {
        let config = EncoderConfig { width, height, fps: 30, bitrate: 4_000_000 };
        let (mut encode, packets) = Hardware.encoder(config);
        let (mut viewer, pictures) = Hardware.viewer();
        for n in 0..10 {
            encode(&picture(1280, 720, n), u64::from(n) * 3000, n == 5);
            let packet = packets.recv_timeout(WAIT).unwrap();
            assert_eq!(packet.keyframe, n == 0 || n == 5, "frame {n}");
            assert_eq!(packet.time, u64::from(n) * 3000);
            viewer.decode(&packet.data, packet.time).unwrap();
            let p = pictures.recv_timeout(WAIT).unwrap();
            assert_eq!((p.width, p.height), (width, height));
            if n == 9 {
                check_colours(&p);
            }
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

/// A window that is resized while somebody watches.
#[test]
fn a_viewer_follows_the_size_of_the_stream() {
    let (mut viewer, pictures) = Hardware.viewer();
    let mut time = 0;
    for (width, height) in [(640, 360), (1280, 720), (500, 700)] {
        let (mut encode, packets) = Hardware.encoder(EncoderConfig { width, height, fps: 30, bitrate: 4_000_000 });
        for n in 0..5 {
            time += 3000;
            encode(&picture(width, height, n), time, false);
            let p = packets.recv_timeout(WAIT).unwrap();
            viewer.decode(&p.data, p.time).unwrap();
        }
        let last = pictures.try_iter().last().expect("a picture");
        assert_eq!((last.width, last.height), (width, height));
        check_colours(&last);
    }
}

/// A window that is being resized needs a new encoder for every picture.
#[test]
fn encoders_come_and_go_without_losing_a_picture() {
    let gpu = Gpu::open().unwrap();
    let (tx, packets) = mpsc::channel();
    let start = Instant::now();
    for n in 0..200 {
        let (width, height) = (640 + n % 50 * 2, 360 + n % 40 * 2);
        let tx = tx.clone();
        let on_packet = move |_, keyframe, _: &[u8]| {
            let _ = tx.send(keyframe);
        };
        let config = EncoderConfig { width, height, fps: 60, bitrate: 4_000_000 };
        let mut encoder = encoder::Encoder::new(gpu.clone(), config, Box::new(on_packet)).unwrap();
        encoder.encode(&upload(&gpu, &picture(width, height, n)), 0, false).unwrap();
        drop(encoder);
        assert_eq!(packets.try_iter().collect::<Vec<_>>(), [true], "encoder {n}");
    }
    println!("{:?} for each", start.elapsed() / 200);
}

/// Only a part of a texture is in use while a window shrinks.
#[test]
fn a_preview_is_small_and_has_true_colours() {
    let gpu = Gpu::open().unwrap();
    let source = upload(&gpu, &picture(1280, 720, 0));
    let Image::Pixels { width, height, data } = preview::shrink(&gpu, &source.texture, (1280, 720)).unwrap() else {
        panic!("not in memory")
    };
    assert_eq!((width, height), (416, 234));
    assert!(data.chunks(4).all(|p| p[3] == 255));
    check_colours(&Picture { width, height, data: data.to_vec() });
}

#[test]
fn the_unused_part_of_a_texture_is_left_out() {
    let gpu = Gpu::open().unwrap();
    let (tx, packets) = mpsc::channel();
    let on_packet = move |_, _, data: &[u8]| drop(tx.send(data.to_vec()));
    let config = EncoderConfig { width: 320, height: 180, fps: 30, bitrate: 4_000_000 };
    let mut encoder = encoder::Encoder::new(gpu.clone(), config, Box::new(on_packet)).unwrap();
    // The top left quadrant.
    let part = encoder::Frame { size: (640, 360), ..upload(&gpu, &picture(1280, 720, 0)) };
    encoder.encode(&part, 0, false).unwrap();
    let (mut viewer, pictures) = Hardware.viewer();
    viewer.decode(&packets.recv_timeout(WAIT).unwrap(), 0).unwrap();
    let got = pictures.recv_timeout(WAIT).unwrap();
    for (x, y) in [(10, 10), (310, 10), (10, 170), (310, 170)] {
        let [r, g, b] = rgb_at(&got, x, y);
        assert!(r > 200 && g < 50 && b < 50, "{x}, {y}: {r} {g} {b}");
    }
}

#[test]
fn the_bitrate_can_change_on_the_way() {
    let gpu = Gpu::open().unwrap();
    let (tx, packets) = mpsc::channel();
    let on_packet = move |_, _, data: &[u8]| {
        let _ = tx.send(data.len());
    };
    let config = EncoderConfig { width: 1280, height: 720, fps: 60, bitrate: 8_000_000 };
    let mut encoder = encoder::Encoder::new(gpu.clone(), config, Box::new(on_packet)).unwrap();
    let mut state = 1u32;
    // Noise takes whatever there is.
    let frames: Vec<_> = (0..8)
        .map(|_| {
            let mut random = || {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            };
            let data: Vec<u8> = (0..1280 * 720).flat_map(|_| [random(), random(), random(), 255]).collect();
            upload(&gpu, &frame(1280, 720, data))
        })
        .collect();
    let mut time = 0;
    let mut rate = |bitrate, fps: u32| {
        encoder.set_rate(bitrate, fps);
        // Two seconds.
        let count = fps as usize * 2;
        let sizes: Vec<_> = (0..count)
            .map(|n| {
                encoder.encode(&frames[n % 8], time, false).unwrap();
                time += u64::from(90_000 / fps);
                packets.recv_timeout(WAIT).unwrap()
            })
            .collect();
        // The second half: by then the encoder has adapted.
        sizes[count / 2..].iter().map(|size| size * 8).sum::<usize>()
    };
    let (high, low) = (rate(8_000_000, 60), rate(2_000_000, 60));
    println!("asked for 8 and 2 Mbit/s, got {high} and {low}");
    assert!((6_000_000..10_000_000).contains(&high) && low < high / 2, "{high}, {low}");
    // Skipped frames leave their bits to the others.
    for fps in [30, 15] {
        let got = rate(8_000_000, fps);
        println!("asked for 8 Mbit/s at {fps} fps, got {got}");
        assert!((6_000_000..10_000_000).contains(&got), "{fps} fps: {got}");
    }
}

#[test]
fn a_delta_frame_without_a_keyframe_is_an_error() {
    let mut viewer = Hardware.viewer().0;
    assert!(viewer.decode(&[0, 0, 0, 1, 0x41, 1, 2, 3], 0).is_err());
}

#[test]
fn times_survive_the_other_clock() {
    for time in (0..200_000).chain([90_000 * 3600 * 24 + 1]) {
        assert_eq!(from_system(to_system(time)), time);
    }
}

/// `cargo test -p sleep-plugin-video-windows --release -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench() {
    for (width, height) in [(1920, 1080), (3840, 2160)] {
        let config = EncoderConfig { width, height, fps: 60, bitrate: suggested_bitrate(width, height, 60) };
        let (tx, packets) = mpsc::channel();
        let on_packet = move |time, _, data: &[u8]| drop(tx.send((Instant::now(), time, data.to_vec())));
        let gpu = Gpu::open().unwrap();
        let mut encoder = encoder::Encoder::new(gpu.clone(), config, Box::new(on_packet)).unwrap();
        let (mut viewer, pictures) = Hardware.viewer();
        let frames: Vec<_> = (0..4).map(|n| upload(&gpu, &picture(width, height, n * 20))).collect();

        // Paced by itself: latency of each stage.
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
            println!("{height}p {name}: median {:?}, p95 {:?}", t[t.len() / 2], t[t.len() * 95 / 100]);
        }

        // Without waiting: what the encoder can do at most.
        let start = Instant::now();
        for n in 180..480u32 {
            encoder.encode(&frames[n as usize % 4], u64::from(n) * 1500, false).unwrap();
        }
        let got = (0..300).take_while(|_| packets.recv_timeout(WAIT).is_ok()).count();
        println!("{height}p encoding: {:.0} fps", got as f64 / start.elapsed().as_secs_f64());
    }
}
