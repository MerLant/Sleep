//! Acoustic echo cancellation (AEC3 via `sonora`).

use sleep_plugin::sound::{Block, CHUNK, Kind, Node, SAMPLE_RATE};
use sonora::config::EchoCanceller;
use sonora::{AudioProcessing, Config, StreamConfig};

sleep_plugin::export!(nodes = NODES);

pub const NODES: &[Kind] = &[Kind {
    name: "Эхоподавление",
    about: "Убирает звук динамиков из микрофона",
    ..Kind::mono("aec", |_, _| Ok(Box::new(Canceller::new())))
}];

struct Canceller {
    apm: AudioProcessing,
    render_out: [f32; CHUNK],
}

impl Canceller {
    fn new() -> Self {
        let stream = StreamConfig::new(SAMPLE_RATE, 1);
        let config = Config { echo_canceller: Some(EchoCanceller::default()), ..Default::default() };
        let apm = AudioProcessing::builder().config(config).capture_config(stream).render_config(stream).build();
        Self { apm, render_out: [0.0; CHUNK] }
    }
}

impl Node for Canceller {
    fn process(&mut self, block: &mut Block<'_>) -> Result<(), String> {
        self.apm
            .process_render_f32(&[&block.played[..]], &mut [&mut self.render_out[..]])
            .map_err(|e| e.to_string())?;
        self.apm
            .process_capture_f32(&[&block.inputs[0][..]], &mut [&mut block.outputs[0][..]])
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}
