use sleep_plugin::sound::{Block, CHUNK, Kind, Node, Source};

/// The plugin's node for the sound of programs.
pub struct Heard(Box<dyn Node>);

impl Heard {
    pub fn new(kind: &Kind) -> Self {
        Self((kind.create)("".as_ref(), Source::Microphone).unwrap())
    }

    /// The next 10 ms: left and right.
    pub fn next(&mut self) -> [[f32; CHUNK]; 2] {
        let mut outputs = [[0.0; CHUNK]; 2];
        self.0.process(&mut Block { inputs: &[], outputs: &mut outputs, volume: 1.0, packets: &mut vec![] }).unwrap();
        outputs
    }
}
