//! Lists what a plugin lets the user choose, then shares one source for some seconds and
//! reports the frame rate and the load.
//! `cargo run --release -p sleep-media-video --example probe -- <plugin folder> [part of a title] [seconds] [kbit/s]`

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sleep_media_video::{PanelEvent, Share, ShareEvent, Sharer, Stream, Values};
use sleep_plugin::loader;
use sleep_plugin::ui::{Input, column};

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

/// Clicks the first source in the plugin's panel that fits.
fn choose(sharer: Sharer, wanted: &str) -> Result<Stream, String> {
    let (tx, events) = mpsc::channel();
    let panel = sharer.open(Values::new(), None, move |e| drop(tx.send(e)));
    let next = || match events.recv().map_err(|e| e.to_string())? {
        PanelEvent::Shown { views, stream, .. } => Ok((column(views), stream)),
        PanelEvent::Failed(e) => Err(e),
    };
    let view = next()?.0;
    // Whatever can be clicked, with its id.
    let mut sources = vec![];
    view.walk(&mut |v| {
        if let (Some(id), Some(label)) = (&v.id, v.reads()) {
            println!("{id}: {label}");
            sources.extend(id.starts_with("source:").then_some((id, label)));
        }
    });
    let (id, _) = sources.iter().find(|(_, label)| label.contains(wanted)).ok_or("no such source")?;
    panel.input(id.as_str(), Input::Click);
    next()?.1.ok_or_else(|| "something else has to be chosen".into())
}

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let folder = args.first().ok_or("usage: probe <plugin folder> [part of a title] [seconds] [kbit/s]")?;
    let wanted = args.get(1).map_or("", String::as_str);
    let seconds = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(5);
    let bitrate = args.get(3).and_then(|s| s.parse::<u32>().ok()).map_or(u32::MAX, |k| k.saturating_mul(1000));
    let stream = choose(Sharer::of(loader::load(Path::new(folder))?).ok_or("it shows nothing")?, wanted)?;

    let (tx, events) = mpsc::channel();
    let start = Instant::now();
    let _share = Share::start(&stream, bitrate, move |e| drop(tx.send(e)))?;
    let (mut packets, mut bytes, mut first, mut busy) = (0u64, 0, None, cpu());
    while start.elapsed() < Duration::from_secs(seconds) {
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(ShareEvent::Format { width, height, bitrate }) => {
                println!("{:?}: {width}x{height}, up to {} kbit/s", start.elapsed(), bitrate / 1000);
            }
            Ok(ShareEvent::Packet { data, .. }) => {
                if first.is_none() {
                    (first, busy) = (Some(Instant::now()), cpu());
                }
                packets += 1;
                bytes += data.len();
            }
            Ok(ShareEvent::Ended(why)) => return Err(format!("ended: {why}")),
            Err(_) => {}
        }
    }
    let Some(first) = first else { return Err("no packets".into()) };
    let time = first.elapsed().as_secs_f64();
    println!(
        "{:.1} fps, {:.1}% of a CPU core, {:.0} kbit/s",
        packets as f64 / time,
        (cpu() - busy).as_secs_f64() / time * 100.0,
        bytes as f64 * 8.0 / 1000.0 / time
    );
    Ok(())
}
