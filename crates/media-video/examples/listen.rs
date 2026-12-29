//! Lists the programs whose sound a plugin can capture, then listens to some of
//! them, or to everything, and reports level and pitch every second.
//! `cargo run -p sleep-media-video --example listen -- <plugin folder> [seconds] [part of a name[=volume]]...`

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sleep_media_video::{Listen, Listener, Sounds};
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
    // `Firefox=50` is half as loud.
    let volume = |app: &str| {
        names.iter().find_map(|n| {
            let (name, volume) = n.split_once('=').unwrap_or((n, "100"));
            app.contains(name).then(|| volume.parse().unwrap_or(100))
        })
    };
    let sounds: Sounds = if names.is_empty() {
        [(Listen::Everything, 100)].into()
    } else {
        apps.into_iter().filter_map(|a| Some((Listen::App(a.id), volume(&a.name)?))).collect()
    };
    println!("{sounds:?}");

    let (tx, events) = mpsc::channel();
    let start = Instant::now();
    let failed = tx.clone();
    let mut listening = listener.open(
        move |samples| drop(tx.send(Ok(samples.to_vec()))),
        move |sound, e| drop(failed.send(Err(format!("{sound:?}: {e}")))),
    );
    listening.set(&sounds);
    println!("started in {:?}", start.elapsed());
    for _ in 0..seconds {
        let second = Instant::now();
        let mut heard = vec![];
        while let Some(left) = Duration::from_secs(1).checked_sub(second.elapsed()) {
            match events.recv_timeout(left) {
                Ok(Ok(samples)) => heard.extend(samples),
                Ok(Err(e)) => return Err(e),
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
