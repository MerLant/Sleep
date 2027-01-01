//! Sound between a device and the client. Each has a clock of its own, and neither is exact;
//! the device may also have another sample rate.

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Adjustable, Async, FixedAsync, Resampler, SincInterpolationParameters, WindowFunction};
use sleep_plugin::sound::CHUNK;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub struct Flow {
    resampler: Async<f32>,
    channels: usize,
    /// How many samples should be waiting, so that neither side ever waits.
    pub target: usize,
}

impl Flow {
    /// At most this much faster or slower, which cannot be heard.
    const RANGE: f64 = 0.003;

    /// 10 ms at our rate are what comes in, or goes out. The device moves `block` samples at once.
    pub fn new(from: u32, to: u32, ours: FixedAsync, channels: usize, block: usize) -> Result<Self, Error> {
        let sinc = SincInterpolationParameters::new(64, WindowFunction::BlackmanHarris2);
        let ratio = f64::from(to) / f64::from(from);
        let resampler = Async::new_sinc(ratio, 1.0 + Self::RANGE, &sinc, CHUNK, channels, ours)?;
        let most = resampler.input_frames_max().max(resampler.output_frames_max());
        Ok(Self { target: (block + most) * channels, resampler, channels })
    }

    /// How many samples to put into [`process`](Self::process) while so many are waiting.
    pub fn next(&mut self, waiting: usize) -> Result<usize, Error> {
        let excess = (waiting as f64 / self.target as f64 - 1.0).clamp(-1.0, 1.0);
        self.resampler.set_resample_ratio_relative(1.0 - excess * Self::RANGE, true)?;
        Ok(self.resampler.input_frames_next() * self.channels)
    }

    pub fn process(&mut self, input: &[f32]) -> Result<Vec<f32>, Error> {
        let frames = self.resampler.output_frames_next();
        let mut out = vec![0.0; frames * self.channels];
        let input = InterleavedSlice::new(input, self.channels, input.len() / self.channels)?;
        let mut output = InterleavedSlice::new_mut(&mut out, self.channels, frames)?;
        self.resampler.process_into_buffer(&input, &mut output, None)?;
        Ok(out)
    }
}
