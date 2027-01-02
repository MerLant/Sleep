//! Acoustic echo cancellation (WebRTC APM).
//!
//! Building needs `meson` and `ninja`, so the implementation is behind the
//! `bundled` feature, which `cargo plugin build aec` enables.
#![cfg(feature = "bundled")]

use sleep_plugin::sound::{Block, Kind, Node, SAMPLE_RATE};
use webrtc_audio_processing::{Config, Processor, config::EchoCanceller as Aec};

sleep_plugin::export!(nodes = NODES);

pub const NODES: &[Kind] = &[Kind {
    name: "Эхоподавление",
    about: "Убирает звук динамиков из микрофона",
    ..Kind::mono("aec", |_, _| Ok(Box::new(Canceller::new()?)))
}];

struct Canceller(Processor);

impl Canceller {
    fn new() -> Result<Self, String> {
        let processor = Processor::new(SAMPLE_RATE).map_err(|e| e.to_string())?;
        processor.set_config(Config { echo_canceller: Some(Aec::default()), ..Default::default() });
        Ok(Self(processor))
    }
}

impl Node for Canceller {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self.0.analyze_render_frame([&block.played[..]]).map_err(|e| e.to_string())?;
        self.0.process_capture_frame([&mut block.through()[..]]).map_err(|e| e.to_string())?;
        Ok(())
    }
}
