//! How long nodes hold sound back. Nobody has to declare it: it is measured by comparing
//! how loud it is before and after a node. Whatever a node does to a voice, its
//! syllables and pauses stay. The samples themselves are of no use for that: a voice
//! at another pitch has nothing in common with the original.
//!
//! The numbers were tuned on recordings of real calls and checked on others: 12 of
//! 32,000 results were off, by 2 ms. Single comparisons were wrong in one of 30.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use sleep_plugin::sound::Samples;

use crate::graph::Track;

/// Loudness is taken every 0.5 ms.
pub const BINS: usize = 20;
const PER_MS: f32 = 2.0;
/// Speech that is compared: 3 s.
const WINDOW: usize = 300 * BINS;
/// Longest delay that can be found: 200 ms.
const LONGEST: usize = 20 * BINS;
/// Blocks between two comparisons.
const EVERY: usize = 100;
/// Pauses say nothing, and noise suppression removes them.
const SPEECH: f32 = 0.6;
const LEAST_SPEECH: usize = 150;
/// Anything else that is said is less alike than that.
const ALIKE: f32 = 0.85;
/// The result is the median of the last ones, once there are enough.
const KEPT: usize = 9;
const ENOUGH: usize = 5;
/// Comparisons without a result before giving up.
const PATIENCE: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Delay {
    /// Somebody has to speak for some seconds.
    #[default]
    Measuring,
    Ms(f32),
    /// What comes out has nothing to do with what goes in, or is too late.
    Unknown,
}

pub fn loudness(samples: &Samples) -> [f32; BINS] {
    let (bins, _) = samples.as_chunks::<{ crate::CHUNK / BINS }>();
    std::array::from_fn(|i| bins[i].iter().map(|s| s.abs()).sum::<f32>() / bins[i].len() as f32)
}

#[derive(Default)]
struct Trace {
    /// Before and after the node, smoothed over 2 ms.
    heard: [VecDeque<f32>; 2],
    smooth: [f32; 2],
    speech: VecDeque<bool>,
    since: usize,
    found: VecDeque<f32>,
    /// In a row that were not alike.
    vain: usize,
}

impl Trace {
    const BLOCKS: usize = (WINDOW + LONGEST) / BINS;

    fn push(&mut self, heard: &[[f32; BINS]; 2], speech: f32) -> Delay {
        for ((all, smooth), new) in self.heard.iter_mut().zip(&mut self.smooth).zip(heard) {
            for loud in new {
                *smooth += 0.22 * (loud - *smooth);
                all.push_back(*smooth);
            }
            all.drain(..all.len().saturating_sub(WINDOW + LONGEST));
        }
        self.speech.push_back(speech >= SPEECH);
        self.speech.drain(..self.speech.len().saturating_sub(Self::BLOCKS));
        self.since += 1;
        if self.speech.len() == Self::BLOCKS && self.since >= EVERY {
            self.since = 0;
            let speech = self.speech.iter().take(WINDOW / BINS).filter(|s| **s).count();
            if speech >= LEAST_SPEECH {
                let [before, after] = &mut self.heard;
                let best = compare(before.make_contiguous(), after.make_contiguous());
                self.compared(best);
            }
        }
        self.delay()
    }

    fn compared(&mut self, (lag, alike): (usize, f32)) {
        // At the edge the best match may lie beyond.
        if alike >= ALIKE && lag < LONGEST - 1 {
            self.found.push_back(lag as f32 / PER_MS);
            self.found.drain(..self.found.len().saturating_sub(KEPT));
            self.vain = 0;
        } else {
            self.vain += 1;
        }
    }

    fn delay(&self) -> Delay {
        if self.vain >= PATIENCE {
            Delay::Unknown
        } else if self.found.len() >= ENOUGH {
            let mut found: Vec<f32> = self.found.iter().copied().collect();
            found.sort_by(f32::total_cmp);
            Delay::Ms(found[(found.len() - 1) / 2])
        } else {
            Delay::Measuring
        }
    }
}

/// How many steps `after` lags behind, and how alike they are then, up to 1.
fn compare(before: &[f32], after: &[f32]) -> (usize, f32) {
    let n = WINDOW as f64;
    let before = &before[..WINDOW];
    let mean = before.iter().map(|v| f64::from(*v)).sum::<f64>() / n;
    let before: Vec<f32> = before.iter().map(|v| (f64::from(*v) - mean) as f32).collect();
    let power: f64 = before.iter().map(|v| f64::from(*v).powi(2)).sum();
    let first = after[..WINDOW].iter().map(|v| f64::from(*v));
    let (mut sum, mut squares) = first.fold((0.0, 0.0), |(s, q), v| (s + v, q + v * v));
    let mut best = (0, 0.0);
    for lag in 0..LONGEST {
        let mut product = [0.0f32; BINS];
        for (b, a) in before.as_chunks::<BINS>().0.iter().zip(after[lag..lag + WINDOW].as_chunks::<BINS>().0) {
            product.iter_mut().zip(b).zip(a).for_each(|((p, b), a)| *p += b * a);
        }
        let product: f64 = product.iter().map(|p| f64::from(*p)).sum();
        let alike = (product / (power * (squares - sum * sum / n)).max(1e-18).sqrt()) as f32;
        if alike > best.1 {
            best = (lag, alike);
        }
        let (gone, new) = (f64::from(after[lag]), after.get(lag + WINDOW).map_or(0.0, |v| f64::from(*v)));
        sum += new - gone;
        squares += new * new - gone * gone;
    }
    best
}

/// A node by the id it has in the graph.
pub type Key = (Track, Arc<str>);

enum Message {
    Heard { key: Key, heard: [[f32; BINS]; 2], speech: f32 },
    Forget(Key),
    Interrupted(Track),
}

/// Compares on a thread of its own, which ends when this is dropped.
pub struct Delays {
    messages: Sender<Message>,
    news: Receiver<(Key, Delay)>,
    known: HashMap<Key, Delay>,
}

impl Delays {
    pub fn start() -> Self {
        let (messages, inbox) = mpsc::channel();
        let (to_us, news) = mpsc::channel();
        // If the thread does not start, everything stays unmeasured.
        let _ = std::thread::Builder::new().name("audio-delay".into()).spawn(move || run(&inbox, &to_us));
        Self { messages, news, known: HashMap::new() }
    }

    pub fn heard(&self, key: Key, heard: [[f32; BINS]; 2], speech: f32) {
        let _ = self.messages.send(Message::Heard { key, heard, speech });
    }

    /// The node has changed.
    pub fn forget(&mut self, key: Key) {
        self.known.remove(&key);
        let _ = self.messages.send(Message::Forget(key));
    }

    /// What comes next does not follow what was heard: another voice.
    pub fn interrupted(&self, track: Track) {
        let _ = self.messages.send(Message::Interrupted(track));
    }

    pub fn get(&mut self, key: &Key) -> Delay {
        self.known.extend(self.news.try_iter());
        self.known.get(key).copied().unwrap_or_default()
    }
}

fn run(inbox: &Receiver<Message>, news: &Sender<(Key, Delay)>) {
    let mut traces: HashMap<Key, (Trace, Delay)> = HashMap::new();
    for message in inbox {
        match message {
            Message::Heard { key, heard, speech } => {
                let (trace, known) = traces.entry(key.clone()).or_default();
                let delay = trace.push(&heard, speech);
                if delay != std::mem::replace(known, delay) && news.send((key, delay)).is_err() {
                    return;
                }
            }
            Message::Forget(key) => {
                traces.remove(&key);
                // Overtakes what has been on its way.
                let _ = news.send((key, Delay::Measuring));
            }
            Message::Interrupted(track) => {
                for ((of, _), (trace, _)) in &mut traces {
                    if *of == track {
                        *trace =
                            Trace { found: std::mem::take(&mut trace.found), vain: trace.vain, ..Trace::default() };
                    }
                }
            }
        }
    }
}
