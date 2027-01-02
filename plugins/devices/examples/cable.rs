//! Lists the sound devices. Given the two ends of a virtual cable, sends a tone
//! through the engine, out of one end and in at the other, and reports what became
//! of it. Without a cable, a loud speaker and a microphone do as well.
//!
//! `cargo run --release -p sleep-plugin-devices --example cable -- [output] [input] [seconds]`

use std::f32::consts::TAU;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use opus::{Application, Channels, Decoder, Encoder};
use sleep_media_audio::graph::Graph;
use sleep_media_audio::{AudioEngine, AudioEvent, SAMPLE_RATE, Settings, add_nodes};
use sleep_media_core::PreciseTimers;
use sleep_plugin::sound::chosen;
use sleep_plugin_devices::{NODES, device};

/// 20 ms.
const PACKET: usize = 960;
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
    for (plugin, nodes) in [("devices", NODES), ("channel", sleep_plugin_channel::NODES)] {
        add_nodes(plugin, nodes, |kind, source| (kind.create)("".as_ref(), source))?;
    }
    let mut graph = Graph::default();
    graph.install(&NODES.iter().chain(sleep_plugin_channel::NODES).collect::<Vec<_>>());
    let values = [("out", "voice", 0.0), ("in", "device", chosen(input)), ("speakers", "device", chosen(output))];
    for (node, param, value) in values {
        graph.slot_mut(node).ok_or("no such node")?.values.insert(param.into(), value);
    }
    let settings = Settings { graph, ..Settings::default() };
    let (tx, events) = mpsc::channel();
    let engine = AudioEngine::start(settings, move |e| drop(tx.send((Instant::now(), e))))?;
    std::thread::sleep(Duration::from_secs(2));

    let player = engine.player(1, String::new());
    let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Audio)?;
    let start = Instant::now();
    for n in 0..seconds * 50 {
        let tone = |i| ((n * PACKET + i) as f32 * 440.0 % SAMPLE_RATE as f32 / SAMPLE_RATE as f32 * TAU).sin() * LEVEL;
        let pcm: Vec<f32> = (0..PACKET).map(tone).collect();
        let data: Arc<[u8]> = encoder.encode_vec_float(&pcm, 1275)?.into();
        player.play((n * PACKET) as u64, data);
        let next = start + Duration::from_millis(20) * (n as u32 + 1);
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    drop((player, engine));

    let mut decoder = Decoder::new(SAMPLE_RATE, Channels::Mono)?;
    let (mut heard, mut arrived) = (vec![], vec![]);
    for (at, event) in events.iter() {
        match event {
            AudioEvent::Packet { data, .. } => {
                let mut pcm = [0.0; PACKET];
                decoder.decode_float(&data, &mut pcm, false)?;
                heard.extend(pcm);
                arrived.push(at);
            }
            AudioEvent::NodeError(e) => println!("{e}"),
            _ => {}
        }
    }
    let mut gaps: Vec<_> = arrived.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort();
    let Some(longest) = gaps.last() else { return Err("the microphone is silent".into()) };
    println!("{} packets, {:?} apart, at most {longest:?}", arrived.len(), gaps[gaps.len() / 2]);

    // Two periods of the tone each, a little more than 4 ms.
    let window = SAMPLE_RATE as usize * 2 / 440;
    let loud: Vec<bool> = heard
        .chunks(window)
        .map(|w| (w.iter().map(|s| s * s).sum::<f32>() / w.len() as f32).sqrt() > LEVEL * 0.707 / 2.0)
        .collect();
    let first = loud.iter().position(|l| *l).ok_or("nothing of the tone has arrived")?;
    let delay = arrived[first * window / PACKET].saturating_duration_since(start);
    let last = loud.iter().rposition(|l| *l).unwrap_or(first);
    let tone = &loud[first..=last];
    let dropouts = tone.windows(2).filter(|w| w[0] && !w[1]).count();
    let missing = tone.iter().filter(|l| !**l).count() * window * 1000 / SAMPLE_RATE as usize;
    println!("heard after {delay:?}; {dropouts} dropouts, {missing} ms of {} missing", tone.len() * window / 48);
    Ok(())
}
