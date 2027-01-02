//! Lists what a plugin lets the user choose, then shares one source for some seconds, as the
//! client would, and reports the frame rate, the load, and level and pitch of the sound.
//! `cargo run --release -p sleep-plugin-host --example probe -- <plugin folder> [part of a title] [seconds] [kbit/s] [program[=volume]]...`
//!
//! A program is a part of its name; `компьютера` is all that the computer plays.

use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use sleep_plugin::events::Listener;
use sleep_plugin::state::State;
use sleep_plugin::stream::{Action, Feed, Media};
use sleep_plugin::ui::{self, Input};
use sleep_plugin::{Action as Any, Client, Plugin};
use sleep_plugin_host::loader;

const ROOM: i64 = 1;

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

/// Everything on the plugin's page that can be clicked, with its id.
fn elements(plugin: &mut dyn Plugin) -> Vec<(String, String)> {
    let mut found = vec![];
    for part in &plugin.view() {
        part.view.walk(&mut |v| {
            if let (Some(id), Some(label)) = (&v.id, v.reads()) {
                found.push((id.clone(), label.to_owned()));
            }
        });
    }
    found
}

/// Clicks the first source on the plugin's page that fits, and what is to be heard with it.
fn choose(plugin: &mut dyn Plugin, wanted: &str, programs: &[String]) -> Result<(), String> {
    let all = elements(plugin);
    for (id, label) in &all {
        println!("{id}: {label}");
    }
    let find = |kind: &str, wanted: &str| all.iter().find(|(id, label)| id.starts_with(kind) && label.contains(wanted));
    let (source, _) = find("source:", wanted).ok_or("no such source")?;
    plugin.input(source, Input::Click);
    for program in programs {
        let (name, volume) = program.split_once('=').unwrap_or((program, "100"));
        let (id, _) = find("mute:", name).ok_or(format!("{name} cannot be heard"))?;
        plugin.input(id, Input::Click);
        let volume = volume.parse().map_err(|_| "a volume is a number")?;
        plugin.input(&id.replacen("mute:", "volume:", 1), Input::Value(volume));
    }
    plugin.input("start", Input::Click);
    Ok(())
}

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let folder = args.first().ok_or("usage: probe <plugin folder> [title] [seconds] [kbit/s] [program[=volume]]...")?;
    let wanted = args.get(1).map_or("", String::as_str);
    let seconds = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(5);
    let bitrate = args.get(3).and_then(|s| s.parse::<u32>().ok()).map_or(u32::MAX, |k| k.saturating_mul(1000));

    let (tx, actions) = mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    // Nothing is remembered from the client, nor for it.
    let data = std::env::temp_dir().join(format!("sleep-probe-{}", std::process::id()));
    let library = loader::load(Path::new(folder))?;
    let client = Client::new(listener.events(), library.directory.clone(), data);
    let mut plugin = (library.exports.open)(client.clone())?;
    let state = State { room: Some(ROOM), connected: true, ..State::default() };
    client.set_state(Arc::new(state.clone()));
    plugin.input("open", Input::Click);
    let page = actions.try_iter().find_map(|a| if let Any::Ui(ui::Action::Open(page)) = a { Some(page) } else { None });
    client.set_state(Arc::new(State { page: Some(page.ok_or("it shows nothing")?), ..state }));
    choose(&mut *plugin, wanted, args.get(4..).unwrap_or_default())?;

    let start = Instant::now();
    let feed: Feed = loop {
        match actions.recv_timeout(Duration::from_secs(30)).map_err(|_| "nothing is shown")? {
            Any::Stream(Action::Publish { spec, feed }) if spec.room == ROOM => break feed,
            Any::Ui(ui::Action::Notify(text)) => return Err(text),
            _ => {}
        }
    };
    println!("started in {:?}", start.elapsed());
    let (tx, got) = mpsc::channel();
    feed.set_uplink(Some(bitrate.into()));
    feed.attach(move |media| match media {
        Media::DesiredBitrate(bps) => println!("desired {bps} bit/s"),
        Media::Packet { data, .. } => drop(tx.send(data.len())),
    });
    let (start, busy) = (Instant::now(), cpu());
    let (mut packets, mut bytes) = (0u64, 0);
    while start.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(2));
        got.try_iter().for_each(|size| (packets, bytes) = (packets + 1, bytes + size));
        for action in actions.try_iter() {
            match action {
                Any::Ui(ui::Action::Notify(text)) => println!("{text}"),
                Any::Stream(Action::End(_)) => return Err("ended".into()),
                _ => {}
            }
        }
    }
    let time = start.elapsed().as_secs_f64();
    println!(
        "{:.1} fps, {:.1}% of a CPU core, {:.0} kbit/s",
        packets as f64 / time,
        (cpu() - busy).as_secs_f64() / time * 100.0,
        bytes as f64 * 8.0 / 1000.0 / time
    );
    Ok(())
}
