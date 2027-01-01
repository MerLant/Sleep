//! Echo cancellation.

use std::sync::{Mutex, PoisonError};

use sleep_plugin::sound::{CHUNK, SAMPLE_RATE, Samples};
use webrtc_audio_processing::{Config, Processor, config::EchoCanceller as Aec};

/// By all speakers, since a microphone asked last. They take turns on one thread.
static PLAYED: Mutex<Samples> = Mutex::new([0.0; CHUNK]);

pub fn played(samples: &Samples) {
    let mut all = PLAYED.lock().unwrap_or_else(PoisonError::into_inner);
    all.iter_mut().zip(samples).for_each(|(a, s)| *a += s);
}

pub struct Canceller(Option<Processor>);

impl Default for Canceller {
    fn default() -> Self {
        let config = Config { echo_canceller: Some(Aec::default()), ..Default::default() };
        let new = Processor::new(SAMPLE_RATE).inspect(|p| p.set_config(config));
        Self(new.inspect_err(|e| tracing::warn!("echo cancellation unavailable: {e}")).ok())
    }
}

impl Canceller {
    pub fn clean(&mut self, samples: &mut Samples) {
        let mut all = PLAYED.lock().unwrap_or_else(PoisonError::into_inner);
        let mut played = std::mem::replace(&mut *all, [0.0; CHUNK]);
        if let Some(p) = &mut self.0 {
            let _ = p.process_render_frame([&mut played[..]]);
            let _ = p.process_capture_frame([&mut samples[..]]);
        }
    }
}
