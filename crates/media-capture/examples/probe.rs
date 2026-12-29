//! Lists what a plugin can capture, then captures and encodes one source for
//! some seconds and reports the frame rate and the load.
//! `cargo run --release -p sleep-media-capture --example probe -- <plugin folder>... [part of a title] [seconds]`
//!
//! One of the plugins has to capture the screen, one to encode.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use sleep_media_capture::{Capture, Event, available, load_plugin, sources};
use sleep_media_video::{Codec, Encoder, EncoderConfig, suggested_bitrate};

/// Time all threads of this process have spent on a CPU.
#[cfg(unix)]
fn cpu() -> Duration {
    // SAFETY: fills in a plain structure.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    let time = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    time(usage.ru_utime) + time(usage.ru_stime)
}
#[cfg(not(unix))]
fn cpu() -> Duration {
    Duration::ZERO
}

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let folders: Vec<_> = args.iter().map(Path::new).take_while(|p| p.is_dir()).collect();
    let mut rest = args.iter().skip(folders.len());
    let wanted = rest.next().map_or("", String::as_str);
    let seconds = rest.next().and_then(|s| s.parse().ok()).unwrap_or(5);
    let mut names = vec![];
    for folder in folders {
        if !(load_plugin(folder)? | sleep_media_video::load_plugin(folder)?) {
            return Err(format!("{} neither captures the screen nor has a codec", folder.display()));
        }
        names.extend(folder.file_name().and_then(|n| n.to_str()).map(str::to_owned));
    }
    if !available(&names) {
        return Err("usage: probe <plugin folder>... [part of a title] [seconds]".into());
    }
    let list = sources(&names)?;
    println!("{} sources", list.len());
    let source = list.iter().find(|s| s.title.contains(wanted)).ok_or("no such source")?;

    let (tx, rx) = mpsc::sync_channel(1);
    let (limits, fps) = ((1920, 1080), 60);
    let codec = Codec::for_encoding(&names).ok_or("none of the plugins encodes video")?;
    println!("codec: {}", codec.plugin());
    let start = Instant::now();
    let _capture = Capture::start(&source.target, limits, fps, codec.formats(), move |e| drop(tx.try_send(e)))?;
    let mut encoder: Option<(Encoder, (u32, u32))> = None;
    let bytes = Arc::new(AtomicU64::new(0));
    let (mut frames, mut first, mut busy) = (0u64, None, cpu());
    while start.elapsed() < Duration::from_secs(seconds) {
        let frame = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Frame(frame)) => frame,
            Ok(Event::Ended(why)) => return Err(format!("ended: {why}")),
            Err(_) => continue,
        };
        let size = frame.size();
        if encoder.as_ref().is_none_or(|(_, s)| *s != size) {
            println!("{:?}: {}x{}", start.elapsed(), size.0, size.1);
            let (width, height) = sleep_media_capture::fit(size.0, size.1, limits.0, limits.1);
            let config = EncoderConfig { width, height, fps, bitrate: suggested_bitrate(width, height, fps) };
            let bytes = bytes.clone();
            let opened = Encoder::new(codec, config, move |p| {
                bytes.fetch_add(p.data.len() as u64, Ordering::Relaxed);
            });
            encoder = Some((opened.map_err(|e| e.to_string())?, size));
        }
        if first.is_none() {
            (first, busy) = (Some(Instant::now()), cpu());
        }
        let Some((encoder, _)) = &mut encoder else { continue };
        encoder.encode(&frame, start.elapsed().as_micros() as u64 * 9 / 100, false).map_err(|e| e.to_string())?;
        frames += 1;
    }
    let Some(first) = first else { return Err("no frames".into()) };
    let time = first.elapsed().as_secs_f64();
    println!(
        "{:.1} fps, {:.1}% of a CPU core, {:.0} kbit/s",
        frames as f64 / time,
        (cpu() - busy).as_secs_f64() / time * 100.0,
        bytes.load(Ordering::Relaxed) as f64 * 8.0 / 1000.0 / time
    );
    Ok(())
}
