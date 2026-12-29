//! cpal streams reduced to rings of f32 at some rate: mono from the microphone,
//! stereo to the speakers.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream, SupportedStreamConfig, SupportedStreamConfigRange};
use rtrb::{Consumer, Producer, RingBuffer};
use tracing::{info, warn};

use crate::{AudioError, SAMPLE_RATE};

fn names(devices: Result<impl Iterator<Item = Device>, cpal::Error>) -> Vec<String> {
    devices.map(|d| d.map(|d| d.to_string()).collect()).unwrap_or_default()
}

pub fn input_devices() -> Vec<String> {
    names(cpal::default_host().input_devices())
}

pub fn output_devices() -> Vec<String> {
    names(cpal::default_host().output_devices())
}

/// The named device, or the system default when it is unset or unplugged.
fn pick(
    wanted: Option<&str>,
    devices: Result<impl Iterator<Item = Device>, cpal::Error>,
    default: Option<Device>,
    what: &'static str,
) -> Result<Device, AudioError> {
    let named = wanted.and_then(|name| devices.ok()?.find(|d| d.to_string() == name));
    named.or(default).ok_or(AudioError::NoDevice(what))
}

/// Prefer 48 kHz to avoid resampling; otherwise what the OS suggests.
fn choose(
    ranges: impl Iterator<Item = SupportedStreamConfigRange>,
    default: SupportedStreamConfig,
) -> SupportedStreamConfig {
    if default.sample_rate() == SAMPLE_RATE {
        return default;
    }
    ranges
        .filter(|r| r.channels() == default.channels() && r.sample_format() == default.sample_format())
        .find_map(|r| r.try_with_sample_rate(SAMPLE_RATE))
        .unwrap_or(default)
}

pub struct Input {
    pub ring: Consumer<f32>,
    pub rate: u32,
    _stream: Stream,
}

pub struct Output {
    /// Left and right.
    pub ring: Producer<[f32; 2]>,
    pub rate: u32,
    /// Largest block the device has asked for, in frames.
    pub block: Arc<AtomicUsize>,
    _stream: Stream,
}

/// Half a second: far more than ever queued, just a safety margin.
fn ring_size(rate: u32) -> usize {
    rate as usize / 2
}

fn on_error(failed: Arc<AtomicBool>) -> impl FnMut(cpal::Error) + Send + 'static {
    move |e| {
        use cpal::ErrorKind::*;
        // Glitches are worth a log line only; a lost device needs new streams.
        if matches!(e.kind(), DeviceNotAvailable | StreamInvalidated) {
            failed.store(true, Ordering::Relaxed);
        }
        warn!("audio stream: {e}");
    }
}

/// Mono from the first two channels. Further ones are loopback or auxiliary
/// inputs on audio interfaces. A microphone plugged into one input leaves the
/// other silent, and averaging with silence would halve its level.
#[derive(Default)]
struct Downmix {
    left: f32,
    right: f32,
}

impl Downmix {
    /// Level smoothing: about 100 ms at 48 kHz.
    const RATE: f32 = 1.0 / 4800.0;
    /// 20 dB in power.
    const DOMINANT: f32 = 100.0;

    fn mix(&mut self, left: f32, right: f32) -> f32 {
        self.left += (left * left - self.left) * Self::RATE;
        self.right += (right * right - self.right) * Self::RATE;
        if self.left > self.right * Self::DOMINANT {
            left
        } else if self.right > self.left * Self::DOMINANT {
            right
        } else {
            (left + right) / 2.0
        }
    }
}

pub fn open_input(name: Option<&str>, failed: Arc<AtomicBool>) -> Result<Input, AudioError> {
    let host = cpal::default_host();
    let device = pick(name, host.input_devices(), host.default_input_device(), "input")?;
    let config = choose(device.supported_input_configs()?, device.default_input_config()?);
    info!("microphone: {device}, {} Hz, {} ch", config.sample_rate(), config.channels());
    let (producer, ring) = RingBuffer::new(ring_size(config.sample_rate()));
    let stream = match config.sample_format() {
        SampleFormat::F32 => capture::<f32>(&device, &config, producer, failed),
        SampleFormat::I16 => capture::<i16>(&device, &config, producer, failed),
        SampleFormat::I32 => capture::<i32>(&device, &config, producer, failed),
        SampleFormat::U16 => capture::<u16>(&device, &config, producer, failed),
        other => Err(AudioError::Format(other)),
    }?;
    stream.play()?;
    Ok(Input { ring, rate: config.sample_rate(), _stream: stream })
}

fn capture<T: SizedSample>(
    device: &Device,
    config: &SupportedStreamConfig,
    mut ring: Producer<f32>,
    failed: Arc<AtomicBool>,
) -> Result<Stream, AudioError>
where
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels()).max(1);
    let mut downmix = Downmix::default();
    let stream = device.build_input_stream(
        config.config(),
        move |data: &[T], _: &_| {
            for frame in data.chunks_exact(channels) {
                let left = f32::from_sample_(frame[0]);
                let right = frame.get(1).map_or(left, |s| f32::from_sample_(*s));
                // Full ring: the worker is stalled, newest samples are lost.
                let _ = ring.push(downmix.mix(left, right));
            }
        },
        on_error(failed),
        None,
    )?;
    Ok(stream)
}

pub fn open_output(name: Option<&str>, failed: Arc<AtomicBool>) -> Result<Output, AudioError> {
    let host = cpal::default_host();
    let device = pick(name, host.output_devices(), host.default_output_device(), "output")?;
    let config = choose(device.supported_output_configs()?, device.default_output_config()?);
    info!("speakers: {device}, {} Hz, {} ch", config.sample_rate(), config.channels());
    let (ring, consumer) = RingBuffer::new(ring_size(config.sample_rate()));
    let block = Arc::new(AtomicUsize::new(0));
    let stream = match config.sample_format() {
        SampleFormat::F32 => render::<f32>(&device, &config, consumer, block.clone(), failed),
        SampleFormat::I16 => render::<i16>(&device, &config, consumer, block.clone(), failed),
        SampleFormat::I32 => render::<i32>(&device, &config, consumer, block.clone(), failed),
        SampleFormat::U16 => render::<u16>(&device, &config, consumer, block.clone(), failed),
        other => Err(AudioError::Format(other)),
    }?;
    stream.play()?;
    Ok(Output { ring, rate: config.sample_rate(), block, _stream: stream })
}

fn render<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: &SupportedStreamConfig,
    mut ring: Consumer<[f32; 2]>,
    block: Arc<AtomicUsize>,
    failed: Arc<AtomicBool>,
) -> Result<Stream, AudioError> {
    let channels = usize::from(config.channels()).max(1);
    let stream = device.build_output_stream(
        config.config(),
        move |data: &mut [T], _: &_| {
            block.fetch_max(data.len() / channels, Ordering::Relaxed);
            for frame in data.chunks_exact_mut(channels) {
                spread(ring.pop().unwrap_or_default(), frame);
            }
        },
        on_error(failed),
        None,
    )?;
    Ok(stream)
}

/// A single speaker, and any beyond the first two, get both sides.
fn spread<T: SizedSample + FromSample<f32>>([left, right]: [f32; 2], frame: &mut [T]) {
    frame.fill(T::from_sample_(f32::midpoint(left, right)));
    if let [l, r, ..] = frame {
        (*l, *r) = (T::from_sample_(left), T::from_sample_(right));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_fits_any_number_of_speakers() {
        let spread = |n| {
            let mut frame = vec![9.0f32; n];
            super::spread([0.5, 0.25], &mut frame);
            frame
        };
        assert_eq!((spread(1), spread(2)), (vec![0.375], vec![0.5, 0.25]));
        assert_eq!(spread(4), [0.5, 0.25, 0.375, 0.375]);
    }

    #[test]
    fn a_single_live_channel_keeps_its_level() {
        let mut one = Downmix::default();
        let mut both = Downmix::default();
        for _ in 0..1000 {
            one.mix(0.0001, 0.5);
            both.mix(0.4, 0.5);
        }
        assert_eq!(one.mix(0.0001, 0.5), 0.5);
        assert_eq!(both.mix(0.4, 0.5), 0.45);
    }
}
