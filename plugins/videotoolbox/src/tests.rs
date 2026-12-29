use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use objc2_core_foundation::CFRetained;
use objc2_core_video::*;
use sleep_media_video::{Codec, Decoder, Encoder, EncoderConfig, Frame, Output, suggested_bitrate};

use super::apple;

/// The other codec, to check that they understand each other. Two libraries
/// that export the same function cannot be linked together, hence its source.
#[path = "../../openh264/src/codec.rs"]
mod openh264_plugin;

fn software() -> Codec {
    struct Software;
    impl sleep_plugin::codec::Describe for Software {
        const CODEC: sleep_plugin::codec::Codec = openh264_plugin::CODEC;
    }
    static RAW: sleep_plugin::codec::RawCodec = sleep_plugin::codec::export::<Software>();
    Codec::from_raw("openh264", &RAW).unwrap()
}

const WAIT: Duration = Duration::from_secs(5);

fn plugin() -> Codec {
    // SAFETY: a description that lives forever.
    Codec::from_raw("videotoolbox", unsafe { &*super::sleep_plugin_codec() }).unwrap()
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
    Frame::bgra(width, height, width * 4, data).unwrap()
}

fn rgb_at(frame: &Frame, x: u32, y: u32) -> [u8; 3] {
    let i = (y * frame.stride() + x * 4) as usize;
    let pixels = frame.pixels().unwrap();
    [pixels[i + 2], pixels[i + 1], pixels[i]]
}

/// A decoder that hands over pictures in memory.
fn decoder(codec: Codec) -> (Decoder, mpsc::Receiver<Frame>) {
    let (tx, pictures) = mpsc::channel();
    let decoder = Decoder::new(codec, None, move |output| match output {
        Output::Picture(p) => drop(tx.send(p)),
        Output::Drawn { .. } => panic!("there is no view"),
    });
    (decoder.unwrap(), pictures)
}

fn check_colours(frame: &Frame) {
    let (width, height) = frame.size();
    for (x, y, want) in [(1, 1, [220, 30, 30]), (3, 1, [30, 200, 30]), (1, 3, [40, 40, 220])] {
        let got = rgb_at(frame, width * x / 4, height * y / 4);
        let close = got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 14);
        assert!(close, "{width}x{height} at {x}/4, {y}/4: {got:?} != {want:?}");
    }
}

#[test]
fn hardware_round_trip_with_scaling_and_true_colours() {
    let (tx, packets) = mpsc::channel();
    let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
    let mut encoder = Encoder::new(plugin(), config, move |p| drop(tx.send(p))).unwrap();
    let (mut decoder, pictures) = decoder(plugin());
    for n in 0..10 {
        encoder.encode(&picture(1280, 720, n), u64::from(n) * 3000, n == 5).unwrap();
        let packet = packets.recv_timeout(WAIT).unwrap();
        assert_eq!(packet.keyframe, n == 0 || n == 5, "frame {n}");
        assert_eq!(packet.time, u64::from(n) * 3000);
        decoder.decode(&packet.data, packet.time).unwrap();
        let p = pictures.recv_timeout(WAIT).unwrap();
        assert_eq!(p.size(), (640, 360));
        if n == 9 {
            check_colours(&p);
        }
    }
}

/// What a viewer without the plugin does with this stream, and back.
#[test]
fn interoperates_with_the_software_codec() {
    let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
    for (from, to) in [(plugin(), software()), (software(), plugin())] {
        let (tx, packets) = mpsc::channel();
        let mut encoder = Encoder::new(from, config, move |p| drop(tx.send(p))).unwrap();
        let (mut decoder, pictures) = decoder(to);
        for n in 0..5 {
            encoder.encode(&picture(1280, 720, n), u64::from(n) * 3000, false).unwrap();
            let p = packets.recv_timeout(WAIT).unwrap();
            decoder.decode(&p.data, p.time).unwrap();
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
    for (from, to) in [(plugin(), plugin()), (plugin(), software()), (software(), plugin())] {
        let (tx, packets) = mpsc::channel();
        let mut encoder = Encoder::new(from, config, move |p| drop(tx.send(p))).unwrap();
        let (mut decoder, pictures) = decoder(to);
        for n in 0..30 {
            let row: Vec<u8> = (0..640).flat_map(|x| if is_block(n, x) { [255; 4] } else { GREEN }).collect();
            let rows = [GREEN.repeat(640 * 120), row.repeat(120), GREEN.repeat(640 * 120)].concat();
            encoder.encode(&Frame::bgra(640, 360, 640 * 4, rows).unwrap(), u64::from(n) * 3000, false).unwrap();
            let p = packets.recv_timeout(WAIT).unwrap();
            decoder.decode(&p.data, p.time).unwrap();
            let got = pictures.recv_timeout(WAIT).unwrap();
            let wrong = (0..640).filter(|x| (rgb_at(&got, *x, 180)[0] > 150) != is_block(n, *x)).count();
            assert!(wrong <= 4, "{} to {}, picture {n}: {wrong} columns", from.plugin(), to.plugin());
        }
    }
}

/// NV12 with the BT.601 matrix, like what the capture plugin delivers.
fn captured(width: u32, height: u32) -> (CFRetained<CVPixelBuffer>, Frame) {
    use sleep_plugin::screen;
    let bgra = picture(width, height, 0).packed().unwrap();
    let source = apple::wrap(screen::Frame::bgra(width, height, width * 4, bgra)).unwrap();
    let mut raw = std::ptr::null_mut();
    // SAFETY: plain FFI; a successful create returns a +1 reference.
    let buffer = unsafe {
        let format = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        let status = CVPixelBufferCreate(None, width as usize, height as usize, format, None, NonNull::from(&mut raw));
        assert_eq!(status, 0);
        CFRetained::from_raw(NonNull::new(raw).unwrap())
    };
    // SAFETY: live buffers of the same size.
    assert_eq!(unsafe { apple::converter().unwrap().transfer_image(&source, &buffer) }, 0);

    unsafe extern "C" fn release(owner: *mut c_void) {
        // SAFETY: the reference given away below, released once.
        drop(unsafe { CFRetained::<CVPixelBuffer>::from_raw(NonNull::new(owner).unwrap().cast()) });
    }
    let owner: *mut c_void = CFRetained::into_raw(buffer.clone()).as_ptr().cast();
    let kind = screen::PIXEL_BUFFER;
    let frame = screen::Frame { kind, width, height, stride: 0, data: owner, owner, release: Some(release) };
    // SAFETY: a valid frame.
    (buffer, unsafe { Frame::from_raw(frame) }.unwrap())
}

/// Pixel buffers go in, at the size of the stream and at another one.
#[test]
fn native_frames_are_encoded() {
    let config = EncoderConfig { width: 640, height: 360, fps: 30, bitrate: 4_000_000 };
    let round_trip = |frame: &Frame, config| {
        let (tx, packets) = mpsc::channel();
        let mut encoder = Encoder::new(plugin(), config, move |p| drop(tx.send(p))).unwrap();
        let (mut decoder, pictures) = decoder(plugin());
        let mut last = None;
        for n in 0..5 {
            encoder.encode(frame, n * 3000, false).unwrap();
            let p = packets.recv_timeout(WAIT).unwrap();
            decoder.decode(&p.data, p.time).unwrap();
            last = Some(pictures.recv_timeout(WAIT).unwrap());
        }
        last.unwrap()
    };
    let (buffer, native) = captured(640, 360);
    for (width, height, as_it_is) in [(640, 360, true), (320, 180, false)] {
        let config = EncoderConfig { width, height, ..config };
        assert_eq!(apple::is_ready(&buffer, &config), as_it_is);
        let last = round_trip(&native, config);
        assert_eq!(last.size(), (width, height));
        check_colours(&last);
    }
    // The software encoder cannot: hence the choice of a format.
    let mut encoder = Encoder::new(software(), config, |_| {}).unwrap();
    assert!(encoder.encode(&native, 0, false).is_err());
}

#[test]
fn a_delta_frame_without_a_keyframe_is_an_error() {
    let mut decoder = decoder(plugin()).0;
    assert!(decoder.decode(&[0, 0, 0, 1, 0x41, 1, 2, 3], 0).is_err());
}

/// `cargo test -p sleep-plugin-videotoolbox --release -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_4k() {
    let (width, height) = (3840, 2160);
    let config = EncoderConfig { width, height, fps: 60, bitrate: suggested_bitrate(width, height, 60) };
    let (tx, packets) = mpsc::channel();
    let mut encoder = Encoder::new(plugin(), config, move |p| drop(tx.send((Instant::now(), p)))).unwrap();
    let (tx, pictures) = mpsc::channel();
    let mut decoder = Decoder::new(plugin(), None, move |_| {
        let _ = tx.send(Instant::now());
    })
    .unwrap();
    let frames: Vec<_> = (0..4).map(|n| picture(width, height, n * 20)).collect();

    // Paced like a live capture: latency of each stage.
    let (mut encode, mut decode) = (vec![], vec![]);
    for n in 0..180u32 {
        let start = Instant::now();
        encoder.encode(&frames[n as usize % 4], u64::from(n) * 1500, false).unwrap();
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
        encoder.encode(&frames[n as usize % 4], u64::from(n) * 1500, false).unwrap();
    }
    let got = (0..300).take_while(|_| packets.recv_timeout(WAIT).is_ok()).count();
    println!("4K encode throughput: {:.0} fps", got as f64 / start.elapsed().as_secs_f64());
}
