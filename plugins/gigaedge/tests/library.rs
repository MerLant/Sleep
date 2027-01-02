//! With the library and the model of the vendor. Needs `cargo plugin build gigaedge`:
//! `cargo test -p sleep-plugin-gigaedge --release -- --ignored --nocapture`

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use sleep_audio_common::{Block, CHUNK, Node, NodeOffer, SAMPLE_RATE, Source, TOPIC_NODES};
use sleep_plugin::events::Listener;
use sleep_plugin::ext;
use sleep_plugin::{Action, Client};
use sleep_plugin_gigaedge::SLEEP_PLUGIN;

fn installed() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/plugins/gigaedge")
}

/// One of the nodes that the plugin offers.
fn node(id: &str) -> Box<dyn Node> {
    let (tx, actions) = mpsc::channel();
    let listener = Listener::new(move |a| drop(tx.send(a)));
    let _plugin = (SLEEP_PLUGIN.exports.open)(Client::new(listener.events(), installed(), PathBuf::new())).unwrap();
    let Ok(Action::Ext(ext::Action::Provide { topic, data, .. })) = actions.try_recv() else {
        panic!("nodes are offered");
    };
    assert_eq!(topic, TOPIC_NODES);
    let offer = unsafe { data.downcast_ref::<NodeOffer>() };
    let kind = offer.kinds.iter().find(|k| k.id == id).unwrap();
    (offer.create)(kind, &installed(), Source::Microphone).unwrap()
}

fn loudness() -> Box<dyn Node> {
    let mut node = node("loudness");
    node.configure(&[-15.0]);
    node
}

fn rms(x: &[f32]) -> f32 {
    (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
}

/// Runs `seconds` of `signal` through `node`; returns the output, the
/// mean and the longest time per chunk.
fn run(node: &mut Box<dyn Node>, seconds: usize, signal: impl Fn(usize) -> f32) -> (Vec<f32>, Duration, Duration) {
    let (mut out, mut total, mut worst) = (vec![], Duration::ZERO, Duration::ZERO);
    let chunks = seconds * 100;
    for c in 0..chunks {
        let input = [std::array::from_fn(|i| signal(c * CHUNK + i))];
        let mut output = [[0.0; CHUNK]];
        let mut block = Block::new(&input, &mut output);
        let start = Instant::now();
        node.process(&mut block).unwrap();
        let took = start.elapsed();
        total += took;
        worst = worst.max(took);
        out.extend(output[0]);
    }
    (out, total / chunks as u32, worst)
}

#[test]
#[ignore = "needs the GigaEdge library"]
fn denoiser_removes_noise_in_real_time() {
    // Rumble, like a fan or a street: random steps through a low-pass.
    let (mut seed, mut level) = (1u32, 0.0f32);
    let rumble: Vec<f32> = (0..10 * SAMPLE_RATE as usize)
        .map(|_| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            level = level * 0.97 + ((seed >> 16) as f32 / 65536.0 - 0.5) * 0.02;
            level
        })
        .collect();
    let mut node = node("giga_edge");
    let (out, mean, worst) = run(&mut node, 10, |i| rumble[i]);
    let (before, after) = (rms(&rumble), rms(&out[out.len() / 2..]));
    println!("denoiser: {mean:?} per 10 ms, worst {worst:?}, noise {before:.4} -> {after:.6}");
    // The model holds back until it has heard speech, so noise alone drops
    // by some 8 dB; after speech it is far more.
    assert!(after < before / 2.0);
    assert!(mean < Duration::from_millis(3));
}

/// The one of Windows would be loaded without a word, and fail later. Needs
/// `RUSTFLAGS="-C target-feature=+crt-static"`, as in releases: otherwise the test itself has
/// brought the runtime of the system already.
#[cfg(windows)]
#[test]
#[ignore = "needs the GigaEdge library"]
fn the_libraries_come_from_our_folder() {
    use libloading::os::windows::Library as Windows;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::GetModuleFileNameW;

    let own = installed().join("lib").canonicalize().unwrap();
    let _node = loudness();
    for name in ["onnxruntime.dll", "msvcp140.dll", "msvcp140_1.dll", "vcruntime140.dll", "vcruntime140_1.dll"] {
        let mut path = [0; 1024];
        let module = Windows::open_already_loaded(name).unwrap().into_raw();
        // SAFETY: the module stays loaded.
        let len = unsafe { GetModuleFileNameW(Some(HMODULE(module as _)), &mut path) } as usize;
        let path = PathBuf::from(String::from_utf16(&path[..len]).unwrap()).canonicalize().unwrap();
        assert_eq!(path.parent(), Some(&*own), "{name}");
    }
}

#[test]
#[ignore = "needs the GigaEdge library"]
fn loudness_raises_a_quiet_voice() {
    let quiet = |i: usize| {
        let t = i as f32 / 48_000.0;
        (t * 200.0 * std::f32::consts::TAU).sin() * 0.02 * (t * 20.0).sin().abs()
    };
    let mut node = loudness();
    let (out, mean, worst) = run(&mut node, 10, quiet);
    let input: Vec<f32> = (0..out.len()).map(quiet).collect();
    let (before, after) = (rms(&input), rms(&out[out.len() / 2..]));
    println!("loudness: {mean:?} per 10 ms, worst {worst:?}, {before:.4} -> {after:.4}");
    assert!(after > before * 2.0);
    assert!(out.iter().all(|s| s.abs() <= 1.0));
}

#[test]
#[ignore = "needs the GigaEdge library"]
fn a_new_target_is_quick_and_takes_effect() {
    let tone = |i: usize| (i as f32 * 200.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.1;
    let mut node = loudness();
    let loud = rms(&run(&mut node, 6, tone).0[4 * 48_000..]);
    let start = Instant::now();
    node.configure(&[-27.0]);
    let took = start.elapsed();
    let quiet = rms(&run(&mut node, 6, tone).0[4 * 48_000..]);
    println!("target -15: {loud:.4}, -27: {quiet:.4}, change took {took:?}");
    assert!(quiet < loud / 2.0);
    assert!(took < Duration::from_millis(5));
}
