//! Sound devices. What they bring and take goes through rings, as their callbacks must never
//! wait.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Stream};
use rtrb::{Consumer, Producer, RingBuffer};
use rubato::FixedAsync;
use sleep_plugin::sound::{SAMPLE_RATE, chosen};

use crate::channels::{Downmix, spread};
use crate::flow::{Error, Flow};

/// Names of all microphones, and of all speakers.
pub fn names() -> [Vec<String>; 2] {
    let host = cpal::default_host();
    let inputs = host.input_devices().map(|all| all.map(|d| d.to_string()).collect());
    let outputs = host.output_devices().map(|all| all.map(|d| d.to_string()).collect());
    [inputs.unwrap_or_default(), outputs.unwrap_or_default()]
}

/// The [chosen] one, or that of the system.
fn pick(choice: f32, mut all: impl Iterator<Item = Device>, default: Option<Device>) -> Result<Device, Error> {
    let found = if choice == 0.0 { default } else { all.find(|d| chosen(&d.to_string()) == choice) };
    Ok(found.ok_or("устройство не подключено")?)
}

/// Our end of an open device.
pub struct Link<R> {
    pub ring: R,
    pub flow: Flow,
}

/// Opens the [chosen] device; the flag is set once it is lost.
pub type Open<R> = fn(f32, Arc<AtomicBool>) -> Result<(Stream, Link<R>), Error>;

/// A device that comes as soon as it can be opened, and again after it was lost. Opening may
/// take long, as the system asks the user for permission, so it has a thread.
pub struct Line<R> {
    coming: Receiver<Link<R>>,
    link: Option<Link<R>>,
    /// Closes the device when this is gone.
    _wanted: Sender<()>,
}

impl<R: Send + 'static> Line<R> {
    pub fn new(choice: f32, open: Open<R>, told: impl Fn(Option<Error>) + Send + 'static) -> Self {
        let ((tx, coming), (_wanted, wanted)) = (mpsc::channel(), mpsc::channel());
        std::thread::spawn(move || {
            loop {
                let lost = Arc::new(AtomicBool::new(false));
                let opened = open(choice, Arc::clone(&lost)).map(|(stream, link)| (stream, tx.send(link)));
                told(opened.as_ref().err().map(|e| e.to_string().into()));
                while wanted.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Timeout) {
                    if opened.is_err() || lost.load(Ordering::Relaxed) {
                        break;
                    }
                }
                if wanted.try_recv() == Err(mpsc::TryRecvError::Disconnected) {
                    return;
                }
            }
        });
        Self { coming, link: None, _wanted }
    }

    /// `None` while it is not there.
    pub fn get(&mut self) -> Option<&mut Link<R>> {
        self.link = self.coming.try_iter().last().or(self.link.take());
        self.link.as_mut()
    }
}

fn on_error(lost: Arc<AtomicBool>) -> impl FnMut(cpal::Error) + Send + 'static {
    move |e| {
        use cpal::ErrorKind::*;
        // Glitches are worth a log line only; a lost device needs a new stream.
        lost.fetch_or(matches!(e.kind(), DeviceNotAvailable | StreamInvalidated), Ordering::Relaxed);
        tracing::warn!("audio stream: {e}");
    }
}

pub fn input(choice: f32, lost: Arc<AtomicBool>) -> Result<(Stream, Link<Consumer<f32>>), Error> {
    let host = cpal::default_host();
    let device = pick(choice, host.input_devices()?, host.default_input_device())?;
    let config = device.default_input_config()?;
    tracing::info!("microphone: {device}, {config:?}");
    // Full if the client is stalled: then the newest samples are lost.
    let (mut producer, ring) = RingBuffer::new(config.sample_rate() as usize);
    let mut downmix = Downmix::default();
    let capture = move |data: &[f32], _: &_| {
        for frame in data.chunks_exact(config.channels().into()) {
            let _ = producer.push(downmix.mix(frame[0], *frame.get(1).unwrap_or(&frame[0])));
        }
    };
    let stream = device.build_input_stream(config.config(), capture, on_error(lost), None)?;
    stream.play()?;
    let flow = Flow::new(config.sample_rate(), SAMPLE_RATE, FixedAsync::Output, 1, stream.buffer_size()? as usize)?;
    Ok((stream, Link { ring, flow }))
}

/// Left and right, in turn.
pub fn output(choice: f32, lost: Arc<AtomicBool>) -> Result<(Stream, Link<Producer<f32>>), Error> {
    let host = cpal::default_host();
    let device = pick(choice, host.output_devices()?, host.default_output_device())?;
    let config = device.default_output_config()?;
    tracing::info!("speakers: {device}, {config:?}");
    let (ring, mut consumer) = RingBuffer::new(2 * config.sample_rate() as usize);
    let render = move |data: &mut [f32], _: &_| {
        for frame in data.chunks_exact_mut(config.channels().into()) {
            spread([(); 2].map(|()| consumer.pop().unwrap_or(0.0)), frame);
        }
    };
    let stream = device.build_output_stream(config.config(), render, on_error(lost), None)?;
    stream.play()?;
    let flow = Flow::new(SAMPLE_RATE, config.sample_rate(), FixedAsync::Input, 2, stream.buffer_size()? as usize)?;
    Ok((stream, Link { ring, flow }))
}
