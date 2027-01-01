//! The capture and the graph both run at 48 kHz stereo, on independent clocks.
use rtrb::Consumer;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Adjustable, Async, FixedAsync, Resampler, SincInterpolationParameters, WindowFunction};
use sleep_plugin::sound::CHUNK;

type Error = Box<dyn std::error::Error + Send + Sync>;
const RANGE: f64 = 0.003;

/// Changes the volume within this block, as a jump would click.
pub fn fade(samples: &mut [f32], from: f32, to: f32) {
    let step = (to - from) / samples.len() as f32;
    samples.iter_mut().enumerate().for_each(|(i, s)| *s *= from + step * (i + 1) as f32);
}

pub struct Inlet {
    ring: Consumer<f32>,
    resampler: Async<f32>,
    target: usize,
    dry: bool,
}

impl Inlet {
    pub fn new(ring: Consumer<f32>, block: usize) -> Result<Self, Error> {
        let sinc = SincInterpolationParameters::new(64, WindowFunction::BlackmanHarris2);
        let resampler = Async::new_sinc(1.0, 1.0 + 2.0 * RANGE, &sinc, CHUNK, 2, FixedAsync::Output)?;
        let target = 2 * (block + resampler.input_frames_max().max(resampler.output_frames_max()));
        Ok(Self { ring, resampler, target, dry: true })
    }

    /// Nothing will come any more.
    pub fn is_over(&self) -> bool {
        self.ring.is_abandoned()
    }

    /// The next 10 ms, channels in turn. `None` if there is not enough.
    pub fn take(&mut self) -> Result<Option<Vec<f32>>, Error> {
        let waiting = self.ring.slots();
        let excess = (waiting as f64 / self.target as f64 - 1.0).clamp(-1.0, 1.0);
        self.resampler.set_resample_ratio_relative(1.0 - excess * RANGE, true)?;
        let need = self.resampler.input_frames_next() * 2;
        self.dry = waiting < if self.dry { self.target } else { need };
        if self.dry {
            return Ok(None);
        }
        // The client was stalled: what is old would only be a delay.
        let old = if waiting > 4 * self.target { waiting - self.target } else { 0 };
        let input: Vec<_> = std::iter::from_fn(|| self.ring.pop().ok()).take(old + need).skip(old).collect();
        let mut out = vec![0.0; 2 * CHUNK];
        let input = InterleavedSlice::new(&input, 2, need / 2)?;
        let mut output = InterleavedSlice::new_mut(&mut out, 2, CHUNK)?;
        self.resampler.process_into_buffer(&input, &mut output, None)?;
        Ok(Some(out))
    }
}
