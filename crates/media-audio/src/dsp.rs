use nnnoiseless::DenoiseState;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler as _};

use crate::{AudioError, CHUNK, SAMPLE_RATE};

/// Streaming mono resampler; a plain copy when the rates match.
pub struct Resampler {
    inner: Option<Fft<f32>>,
    pending: Vec<f32>,
    scratch: Vec<f32>,
}

impl Resampler {
    pub fn new(from: u32, to: u32) -> Result<Self, AudioError> {
        let inner = if from == to {
            None
        } else {
            let chunk = from.min(SAMPLE_RATE) as usize / 100;
            let fft = Fft::new(from as usize, to as usize, chunk, 1, FixedSync::Input)
                .map_err(|e| AudioError::Resampler(e.to_string()))?;
            Some(fft)
        };
        Ok(Self { inner, pending: vec![], scratch: vec![] })
    }

    /// Appends the converted samples to `out`. Input that does not fill a
    /// whole block is kept for the next call.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<(), AudioError> {
        let Some(fft) = &mut self.inner else {
            out.extend_from_slice(input);
            return Ok(());
        };
        self.pending.extend_from_slice(input);
        let mut used = 0;
        loop {
            let need = fft.input_frames_next();
            let Some(block) = self.pending.get(used..used + need) else { break };
            let room = fft.output_frames_max();
            self.scratch.resize(room, 0.0);
            let source = InterleavedSlice::new(block, 1, need).map_err(|e| AudioError::Resampler(e.to_string()))?;
            let mut sink = InterleavedSlice::new_mut(&mut self.scratch, 1, room)
                .map_err(|e| AudioError::Resampler(e.to_string()))?;
            let (_, written) =
                fft.process_into_buffer(&source, &mut sink, None).map_err(|e| AudioError::Resampler(e.to_string()))?;
            out.extend_from_slice(&self.scratch[..written]);
            used += need;
        }
        self.pending.drain(..used);
        Ok(())
    }
}

/// RNNoise. Always runs, because its speech probability drives the gate.
pub struct Denoiser {
    state: Box<DenoiseState<'static>>,
    input: [f32; CHUNK],
    output: [f32; CHUNK],
}

impl Denoiser {
    pub fn new() -> Self {
        Self { state: DenoiseState::new(), input: [0.0; CHUNK], output: [0.0; CHUNK] }
    }

    /// Returns the probability of speech; replaces `chunk` when `apply`.
    pub fn process(&mut self, chunk: &mut [f32], apply: bool) -> f32 {
        // RNNoise was trained on 16-bit sample values.
        for (i, s) in self.input.iter_mut().zip(chunk.iter()) {
            *i = s * 32768.0;
        }
        let speech = self.state.process_frame(&mut self.output, &self.input);
        if apply {
            for (s, o) in chunk.iter_mut().zip(&self.output) {
                *s = o / 32768.0;
            }
        }
        speech
    }
}

/// Voice activity gate: opens at once, closes after a hangover so word
/// endings are not clipped.
#[derive(Default)]
pub struct Gate {
    pub(crate) hold: u32,
}

impl Gate {
    const OPEN_AT: f32 = 0.6;
    /// 300 ms of chunks.
    const HANGOVER: u32 = 30;

    pub fn update(&mut self, speech: f32) -> bool {
        self.hold = if speech >= Self::OPEN_AT { Self::HANGOVER } else { self.hold.saturating_sub(1) };
        self.hold > 0
    }
}

/// Transparent below 0.8, then bends smoothly towards 1.0, so several loud
/// speakers do not produce hard clipping.
pub fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if a <= KNEE {
        return x;
    }
    x.signum() * (KNEE + (1.0 - KNEE) * ((a - KNEE) / (1.0 - KNEE)).tanh())
}

/// Echo canceller front end; a no-op without the `aec` feature.
pub struct EchoCanceller {
    #[cfg(feature = "aec")]
    inner: Option<webrtc_audio_processing::Processor>,
}

#[cfg(feature = "aec")]
impl EchoCanceller {
    pub fn new() -> Self {
        use webrtc_audio_processing::{Config, Processor, config::EchoCanceller as Aec};
        let inner = Processor::new(SAMPLE_RATE)
            .inspect(|p| p.set_config(Config { echo_canceller: Some(Aec::default()), ..Default::default() }))
            .inspect_err(|e| tracing::warn!("echo cancellation unavailable: {e}"))
            .ok();
        Self { inner }
    }
    pub fn played(&mut self, chunk: &[f32]) {
        if let Some(p) = &mut self.inner {
            let mut copy = [0.0; CHUNK];
            copy.copy_from_slice(chunk);
            let _ = p.process_render_frame([&mut copy[..]]);
        }
    }
    pub fn captured(&mut self, chunk: &mut [f32]) {
        if let Some(p) = &mut self.inner {
            let _ = p.process_capture_frame([chunk]);
        }
    }
}

#[cfg(not(feature = "aec"))]
impl EchoCanceller {
    pub fn new() -> Self {
        Self {}
    }
    pub fn played(&mut self, _chunk: &[f32]) {}
    pub fn captured(&mut self, _chunk: &mut [f32]) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_keeps_length_and_pitch() {
        for (from, to) in [(44_100, 48_000), (16_000, 48_000), (48_000, 44_100), (48_000, 48_000)] {
            let tone: Vec<f32> =
                (0..from).map(|i| (i as f32 * 440.0 * std::f32::consts::TAU / from as f32).sin() * 0.5).collect();
            let mut r = Resampler::new(from, to).unwrap();
            let mut out = vec![];
            // Irregular blocks, as devices deliver them.
            for block in tone.chunks(333) {
                r.process(block, &mut out).unwrap();
            }
            let missing = to as usize - out.len();
            assert!(missing < to as usize / 25, "{from}->{to}: {missing} samples missing");
            let body = &out[out.len() / 4..];
            let crossings = body.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count() as f32;
            let hz = crossings * to as f32 / body.len() as f32;
            assert!((hz - 440.0).abs() < 4.0, "{from}->{to}: {hz} Hz");
        }
    }

    #[test]
    fn soft_clip_is_transparent_then_bounded() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert!(soft_clip(4.0) <= 1.0 && soft_clip(-4.0) >= -1.0);
        assert!(soft_clip(0.9) < soft_clip(1.2));
    }

    #[test]
    fn gate_holds_then_closes() {
        let mut g = Gate::default();
        assert!(!g.update(0.1));
        assert!(g.update(0.9));
        let open = (0..100).take_while(|_| g.update(0.0)).count();
        assert_eq!(open as u32, Gate::HANGOVER - 1);
    }
}
