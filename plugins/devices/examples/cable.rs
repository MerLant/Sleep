//! Lists the sound devices. Given the two ends of a virtual cable, sends a tone
//! through the output device, out of one end and in at the other, and reports what became
//! of it. Without a cable, a loud speaker and a microphone do as well.
//!
//! `cargo run --release -p sleep-plugin-devices --example cable -- [output] [input] [seconds]`

use std::f32::consts::TAU;
use std::path::Path;
use std::time::{Duration, Instant};

use sleep_audio_common::{Block, CHUNK, SAMPLE_RATE, Source};
use sleep_media_core::PreciseTimers;
use sleep_plugin::ui::chosen;
use sleep_plugin_devices::{NODES, device};

const LEVEL: f32 = 0.3;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [output, input, rest @ ..] = args.as_slice() else {
        let [inputs, outputs] = device::names();
        println!("outputs: {outputs:#?}\ninputs: {inputs:#?}");
        return Ok(());
    };
    let seconds: usize = rest.first().map_or(Ok(20), |s| s.parse())?;

    let _timers = PreciseTimers::new();
    let mut mic = (NODES[0].create)(Path::new(""), Source::Microphone)?;
    let mut spk = (NODES[1].create)(Path::new(""), Source::Microphone)?;
    mic.configure(&[chosen(input)]);
    spk.configure(&[chosen(output)]);
    std::thread::sleep(Duration::from_secs(1));

    let mut heard = vec![];
    let start = Instant::now();
    for c in 0..seconds * 100 {
        let tone: [f32; CHUNK] = std::array::from_fn(|i| {
            ((c * CHUNK + i) as f32 * 440.0 % SAMPLE_RATE as f32 / SAMPLE_RATE as f32 * TAU).sin() * LEVEL
        });
        let ins = [tone, tone];
        spk.process(&mut Block::new(&ins, &mut []))?;
        let mut out = [[0.0; CHUNK]];
        mic.process(&mut Block::new(&[], &mut out))?;
        heard.extend(out[0]);
        let next = start + Duration::from_millis(10) * (c as u32 + 1);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }

    // Two periods of the tone each, a little more than 4 ms.
    let rate = SAMPLE_RATE as usize;
    let window = rate * 2 / 440;
    let loud: Vec<bool> = heard
        .chunks(window)
        .map(|w| (w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32).sqrt() > LEVEL * 0.707 / 2.0)
        .collect();
    let first = loud.iter().position(|l| *l).ok_or("nothing of the tone has arrived")?;
    let delay = Duration::from_millis((first * window * 1000 / rate) as u64);
    let last = loud.iter().rposition(|l| *l).unwrap_or(first);
    let tone = &loud[first..=last];
    let dropouts = tone.windows(2).filter(|w| w[0] && !w[1]).count();
    let missing = tone.iter().filter(|l| !**l).count() * window * 1000 / rate;
    println!("heard after {delay:?}; {dropouts} dropouts, {missing} ms of {} missing", tone.len() * window / 48);
    Ok(())
}
