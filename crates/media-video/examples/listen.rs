//! Lists the programs whose sound a plugin can capture, then listens to some of
//! them, or to everything, and reports level and pitch every second.
//! `cargo run -p sleep-media-video --example listen -- <plugin folder> [seconds] [part of a name]...`

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sleep_media_video::{Listen, Listener, SoundEvent};
use sleep_plugin::loader;

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let folder = args.first().ok_or("usage: listen <plugin folder> [seconds] [part of a name]...")?;
    let seconds = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let listener = Listener::of(loader::load(Path::new(folder))?).ok_or("this plugin does not capture sound")?;
    let apps = listener.apps()?;
    for app in &apps {
        println!("{}: {}", app.id, app.name);
    }
    let names = args.get(2..).unwrap_or_default();
    let listen = if names.is_empty() {
        Listen::Everything
    } else {
        let wanted = apps.into_iter().filter(|a| names.iter().any(|n| a.name.contains(n.as_str())));
        Listen::Apps(wanted.map(|a| a.id).collect())
    };
    println!("{listen:?}");

    let (tx, events) = mpsc::channel();
    let start = Instant::now();
    let _listening = listener.start(listen, move |e| drop(tx.send(e)))?;
    println!("started in {:?}", start.elapsed());
    for _ in 0..seconds {
        let second = Instant::now();
        let mut heard = vec![];
        while let Some(left) = Duration::from_secs(1).checked_sub(second.elapsed()) {
            match events.recv_timeout(left) {
                Ok(SoundEvent::Samples(samples)) => heard.extend(samples),
                Ok(SoundEvent::Ended(why)) => return Err(format!("ended: {why}")),
                Err(_) => break,
            }
        }
        let describe = |side: usize| {
            let samples: Vec<f32> = heard.iter().skip(side).step_by(2).copied().collect();
            let power = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
            let waves = samples.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
            format!("{:.1} dB, {} Hz", 10.0 * power.max(1e-12).log10(), waves * 48_000 / samples.len().max(1))
        };
        println!("{} frames; left {}; right {}", heard.len() / 2, describe(0), describe(1));
    }
    Ok(())
}
