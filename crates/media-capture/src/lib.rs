//! Screen and window capture, delivered as BGRA frames.
//!
//! `pinray` declares zero-copy handles for all three systems, but as of 0.2.9
//! every backend still returns CPU memory; `convert` is where native handles
//! will be routed to the encoder once it produces them.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use pinray::{
    CaptureEvent, CaptureSession, CaptureSource, CursorMode, FrameData, PixelFormat, SourceId, VideoCaptureTarget,
};
use sleep_media_video::BgraFrame;
use tracing::{info, warn};

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("screen capture: {0}")]
    Backend(#[from] pinray::PinrayError),
    #[error("could not start the capture thread")]
    Thread,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// `None` lets the system choose (primary display, or its own picker on Wayland).
    Display(Option<String>),
    Window(String),
}

#[derive(Debug, Clone)]
pub struct Source {
    pub target: Target,
    pub title: String,
}

/// Displays first, then windows that have a title.
pub fn sources() -> Result<Vec<Source>, CaptureError> {
    let (mut displays, mut windows) = (vec![], vec![]);
    for source in pinray::enumerate_sources()? {
        match source {
            CaptureSource::Display(d) => displays.push(Source {
                title: format!("{} ({}×{})", d.name, d.width, d.height),
                target: Target::Display(Some(d.id.0)),
            }),
            // Systems list every menu bar item and overlay as a "window"; real
            // ones have both a title and an owning application.
            CaptureSource::Window(w) if !w.title.trim().is_empty() => {
                if let Some(app) = w.app_name.filter(|a| !a.trim().is_empty()) {
                    let title = if app == w.title { app } else { format!("{app}: {}", w.title) };
                    windows.push(Source { title, target: Target::Window(w.id.0) });
                }
            }
            _ => {}
        }
    }
    windows.sort_by(|a, b| a.title.cmp(&b.title));
    windows.dedup_by(|a, b| a.title == b.title);
    displays.append(&mut windows);
    Ok(displays)
}

pub enum Event {
    /// `time` is in nanoseconds on a monotonic clock.
    Frame { frame: BgraFrame, time: i64 },
    /// Capture ended, e.g. the window was closed or access was revoked.
    Ended(String),
}

/// A running capture; dropping it stops the thread.
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// `on_event` runs on the capture thread. When it is slow, the backend
    /// drops frames instead of queueing them.
    pub fn start(
        target: &Target,
        fps: u32,
        mut on_event: impl FnMut(Event) + Send + 'static,
    ) -> Result<Self, CaptureError> {
        let target = match target {
            Target::Display(id) => VideoCaptureTarget::Display(SourceId::new(id.as_deref().unwrap_or("auto"))),
            Target::Window(id) => VideoCaptureTarget::Window(SourceId::new(id)),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("capture".into())
            // The session is created on its thread: not every backend is `Send`.
            .spawn(move || {
                if let Err(e) = run(target, fps, &stopped, &mut on_event) {
                    on_event(Event::Ended(e.to_string()));
                }
            })
            .map_err(|_| CaptureError::Thread)?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    target: VideoCaptureTarget,
    fps: u32,
    stop: &AtomicBool,
    on_event: &mut dyn FnMut(Event),
) -> Result<(), CaptureError> {
    let mut session = CaptureSession::builder()
        .video_target(target)
        .pixel_format(PixelFormat::Bgra8888)
        .cursor_mode(CursorMode::Embedded)
        .frame_rate(Some(fps))
        // Freshness over completeness: this is a live stream.
        .queue_depth(2)
        .build()?;
    session.start()?;
    info!("capturing with {:?}", session.backend_info().kind);
    while !stop.load(Ordering::Relaxed) {
        match session.next_event(Some(Duration::from_millis(200))) {
            Ok(CaptureEvent::Video(f)) => {
                let time = f.stream_time_ns;
                match convert(f) {
                    Some(frame) => on_event(Event::Frame { frame, time }),
                    None => warn!("skipping a frame in an unexpected format"),
                }
            }
            Ok(CaptureEvent::End) => {
                on_event(Event::Ended("the captured source is gone".into()));
                break;
            }
            Ok(_) => {}
            // A static screen produces no frames; that is not an error.
            Err(pinray::PinrayError::Timeout(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    session.stop()?;
    Ok(())
}

fn convert(frame: pinray::VideoFrame) -> Option<BgraFrame> {
    match (frame.data, frame.pixel_format) {
        (FrameData::Host(data), PixelFormat::Bgra8888) => {
            Some(BgraFrame { width: frame.width, height: frame.height, stride: frame.stride, data: data.into() })
        }
        _ => None,
    }
}
