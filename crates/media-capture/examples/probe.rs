//! Lists capture sources, then captures the primary display for two seconds.
//! `cargo run -p sleep-media-capture --example probe`

use std::sync::mpsc;
use std::time::{Duration, Instant};

use sleep_media_capture::{Capture, Event, Target, sources};

fn main() {
    match sources() {
        Ok(list) => println!("{} sources", list.len()),
        Err(e) => println!("cannot list sources: {e}"),
    }
    let (tx, rx) = mpsc::channel();
    let capture = Capture::start(&Target::Display(None), 60, move |e| {
        let _ = tx.send(e);
    });
    let _capture = match capture {
        Ok(c) => c,
        Err(e) => return println!("cannot capture: {e}"),
    };
    let (start, mut frames) = (Instant::now(), 0);
    while start.elapsed() < Duration::from_secs(2) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Frame { frame, .. }) => {
                if frames == 0 {
                    println!("first frame after {:?}: {}x{}", start.elapsed(), frame.width, frame.height);
                }
                frames += 1;
            }
            Ok(Event::Ended(why)) => return println!("ended: {why}"),
            Err(_) => {}
        }
    }
    println!("{frames} frames in 2 s");
}
