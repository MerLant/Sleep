//! How many of the captured frames are sent.

use std::time::{Duration, Instant};

use crate::capture::Request;
use crate::encoding::{LOWEST_RATE, MAX_BITRATE, ideal_bitrate};

/// How long there have to be enough bits for more frames before they are sent.
/// Fewer are sent at once.
const PATIENCE: Duration = Duration::from_secs(2);

/// Sends fewer frames when there are not enough bits for all of them: a few sharp ones
/// are better than many that nobody can read.
pub struct Pace {
    /// What the user has chosen.
    full: u32,
    adaptive: bool,
    /// What is sent now: every frame, every second one, every third one…, so that they
    /// stay evenly spaced.
    fps: u32,
    /// Since when there have been enough bits for more.
    better: Option<Instant>,
    /// When the next frame is due.
    next: Option<Instant>,
}

impl Pace {
    pub fn new(request: &Request) -> Self {
        Self { full: request.fps, adaptive: request.adaptive, fps: request.fps, better: None, next: None }
    }

    /// Frames per second that are sent now at most.
    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// The most frames per second that still look good with so many bits.
    fn affordable(&self, (width, height): (u32, u32), bitrate: u32) -> u32 {
        // Somewhat blurred is fine. The limit is for rates that would need more than is ever sent.
        let enough = |fps| (ideal_bitrate(width, height, fps) * 6 / 10).min(u64::from(MAX_BITRATE / 2));
        let mut lowest = self.full;
        for fps in (1..).map(|n| self.full / n).take_while(|fps| *fps >= LOWEST_RATE) {
            if u64::from(bitrate) >= enough(fps) {
                return fps;
            }
            lowest = fps;
        }
        lowest
    }

    /// `bitrate` is what there is now for a picture of this size.
    pub fn adapt(&mut self, now: Instant, size: (u32, u32), bitrate: u32) {
        if !self.adaptive {
            return;
        }
        let (most, safe) = (self.affordable(size, bitrate), self.affordable(size, bitrate / 6 * 5));
        if most < self.fps {
            (self.fps, self.better) = (most, None);
        } else if safe <= self.fps {
            self.better = None;
        } else if now.duration_since(*self.better.get_or_insert(now)) >= PATIENCE {
            (self.fps, self.better) = (safe, None);
        }
    }

    /// Whether a frame that has been captured now is to be sent.
    pub fn takes(&mut self, now: Instant) -> bool {
        if self.fps >= self.full {
            self.next = None;
            return true;
        }
        // Captured frames come a little early or late.
        let slack = Duration::from_secs(1) / self.full / 2;
        let next = self.next.unwrap_or(now);
        if now + slack < next {
            return false;
        }
        let from = if now > next + slack { now } else { next };
        self.next = Some(from + Duration::from_secs(1) / self.fps);
        true
    }
}
