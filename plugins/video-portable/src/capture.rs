//! Screens and windows through `pinray`. It declares zero-copy handles, but as of 0.2.9 every backend still
//! returns CPU memory.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use pinray::{
    CaptureEvent, CaptureSession, CaptureSource, CursorMode, FrameData, PinrayError, PixelFormat, SourceId,
    VideoCaptureTarget,
};
use sleep_plugin::video::{Kind, Request, Share, Sink, Source};
use sleep_plugin_kit::sharing::{Encoding, Frames};

use crate::codec::{Encoder, Frame};

pub fn sources() -> Result<Vec<Source>, String> {
    let (mut displays, mut windows) = (vec![], vec![]);
    for source in pinray::enumerate_sources().map_err(|e| e.to_string())? {
        match source {
            CaptureSource::Display(d) => displays.push(Source {
                title: format!("{} ({}×{})", d.name, d.width, d.height),
                id: format!("display:{}", d.id.0),
                kind: Kind::Screen,
                picture: None,
            }),
            // Systems list every overlay as a "window"; real ones have both a
            // title and an owning application.
            CaptureSource::Window(w) if !w.title.trim().is_empty() => {
                if let Some(app) = w.app_name.filter(|a| !a.trim().is_empty()) {
                    let title = if app == w.title { app.clone() } else { format!("{app}: {}", w.title) };
                    let kind = Kind::Window(Some(app));
                    windows.push(Source { title, id: format!("window:{}", w.id.0), kind, picture: None });
                }
            }
            _ => {}
        }
    }
    windows.sort_by(|a, b| a.title.cmp(&b.title));
    displays.append(&mut windows);
    Ok(displays)
}

struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn start(request: Request, bitrate: u32, sink: Sink) -> Result<Box<dyn Share>, String> {
    let target = match request.source.split_once(':') {
        Some(("display", id)) => VideoCaptureTarget::Display(SourceId::new(id)),
        Some(("window", id)) => VideoCaptureTarget::Window(SourceId::new(id)),
        _ => return Err("неизвестный источник".into()),
    };
    let (encoding, frames) = Encoding::start(&request, bitrate, sink.clone(), Encoder::new)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let thread = std::thread::Builder::new()
        .name("capture".into())
        // The session is created on its thread: not every backend is `Send`.
        .spawn(move || {
            if let Err(e) = run(target, request.fps, &stopped, &sink, &frames) {
                sink.ended(&e.to_string());
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Box::new(encoding.fed_by(Capture { stop, thread: Some(thread) })))
}

fn run(
    target: VideoCaptureTarget,
    fps: u32,
    stop: &AtomicBool,
    sink: &Sink,
    frames: &Frames<Frame>,
) -> Result<(), PinrayError> {
    let mut session = CaptureSession::builder()
        .video_target(target)
        .pixel_format(PixelFormat::Bgra8888)
        .cursor_mode(CursorMode::Embedded)
        .frame_rate(Some(fps))
        // Freshness over completeness: this is a live stream.
        .queue_depth(2)
        .build()?;
    session.start()?;
    while !stop.load(Ordering::Relaxed) {
        match session.next_event(Some(Duration::from_millis(200))) {
            Ok(CaptureEvent::Video(f)) => {
                if let (FrameData::Host(data), PixelFormat::Bgra8888) = (f.data, f.pixel_format) {
                    let (width, height, stride) = (f.width, f.height, f.stride);
                    frames.send(Frame { width, height, stride, data: Arc::new(data) }, (width, height));
                }
            }
            Ok(CaptureEvent::End) => {
                sink.ended("источник закрыт");
                break;
            }
            Ok(_) => {}
            // A static screen produces no frames; that is not an error.
            Err(PinrayError::Timeout(_)) => {}
            Err(e) => return Err(e),
        }
    }
    session.stop()
}
