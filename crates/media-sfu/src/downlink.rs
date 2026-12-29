//! Whether the connection of a viewer can take the screen they watch.
//!
//! One stream goes to all viewers. Its sender lowers the bitrate for the slowest of them,
//! but only so far. Who cannot take even that gets no picture for a while.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How often everything here is looked at.
pub const TICK: Duration = Duration::from_millis(250);
/// What a connection is taken for until something has been sent over it. Packets are not
/// sent much faster than that, so a low one would delay the first picture for everybody.
pub const FIRST_GUESS: u64 = 10_000_000;
/// The estimate needs some probes before it means anything. Also when the picture goes on
/// after a pause: see [`Downlink::before`].
const GRACE: Duration = Duration::from_secs(3);
/// Looked for on every connection, whatever is sent now: the picture may begin to move.
const PLENTY: u64 = 10_000_000;
/// For voices and the sound of the screen.
const SOUND: u64 = 250_000;
/// How long a stream may be too much. The sender needs a moment to react.
const TOLERANCE: Duration = Duration::from_secs(5);
/// Until a paused viewer gets another chance. Doubles if that was too early.
const PAUSE: Duration = Duration::from_secs(5);
/// While it is paused, the connection is measured anew that often: after losses, the
/// estimate may hardly grow by itself.
const REMEASURE: Duration = Duration::from_secs(8);
/// Before the picture goes on, the sender has to lower the bitrate for this viewer again.
const NOTICE: Duration = Duration::from_secs(1);
/// The smallest limit there is. Zero does not survive the way to the sender.
const LEAST_LIMIT: u64 = 100_000;
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// Bits per second over the last moments.
#[derive(Default)]
pub struct Meter {
    frames: VecDeque<(Instant, usize)>,
    bytes: usize,
}

impl Meter {
    const WINDOW: Duration = Duration::from_secs(1);

    pub fn add(&mut self, now: Instant, bytes: usize) {
        self.frames.push_back((now, bytes));
        self.bytes += bytes;
    }

    pub fn rate(&mut self, now: Instant) -> u64 {
        while let Some((_, bytes)) = self.frames.pop_front_if(|(at, _)| now.duration_since(*at) > Self::WINDOW) {
            self.bytes -= bytes;
        }
        self.bytes as u64 * 8 / Self::WINDOW.as_secs()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Paused,
    /// The picture goes on.
    Resumed,
    /// The estimate has to begin again, from this one.
    Remeasure(u64),
}

struct Paused {
    measured: Instant,
    until: Instant,
    /// What was too much. The stream may have more now that nobody slow gets it.
    rate: u64,
    /// Since when it fits again.
    fits: Option<Instant>,
}

pub struct Downlink {
    /// Estimated, bits per second.
    pub capacity: u64,
    since: Instant,
    resumed: Option<Instant>,
    /// The estimate from when the picture went on, until it has settled. The keyframe is a
    /// burst after almost nothing, for which the estimate may fall far below what the
    /// connection takes, and need many seconds to grow again.
    before: Option<u64>,
    /// For how long the stream has been too much, less the time it was not.
    excess: Duration,
    /// The lowest rate in that time: the sender has done what it could.
    least: u64,
    paused: Option<Paused>,
    /// How long the next pause is.
    pause: Duration,
}

impl Downlink {
    pub fn new(now: Instant) -> Self {
        Self {
            capacity: FIRST_GUESS,
            since: now,
            resumed: None,
            before: None,
            excess: Duration::ZERO,
            least: u64::MAX,
            paused: None,
            pause: PAUSE,
        }
    }

    /// Somebody else is watched now. The connection is still the same.
    pub fn restart(&mut self, now: Instant) {
        *self = Self { capacity: self.capacity, ..Self::new(now) };
    }

    pub fn is_paused(&self) -> bool {
        self.paused.is_some()
    }

    fn is_known(&self, now: Instant) -> bool {
        now.duration_since(self.since) >= GRACE
    }

    /// Bits per second that the estimate should look for.
    pub fn wanted(&self, now: Instant, rate: u64) -> u64 {
        let most = PLENTY.max(rate * 2);
        // Probes go beyond that. Too far, and voices on a slow connection would suffer.
        if self.is_known(now) { (self.capacity * 3 / 2).min(most) } else { most }
    }

    /// What the stream may have at most for this viewer. `None` if that does not matter.
    pub fn limit(&self, now: Instant) -> Option<u64> {
        let counts = self.is_known(now) && self.paused.as_ref().is_none_or(|p| p.fits.is_some());
        counts.then(|| (self.capacity * 85 / 100).saturating_sub(SOUND).max(LEAST_LIMIT))
    }

    /// To be called every [`TICK`] with the rate of the stream.
    pub fn tick(&mut self, now: Instant, rate: u64) -> Option<Change> {
        if let Some(paused) = &mut self.paused {
            if now < paused.until || self.capacity < rate.min(paused.rate) * 5 / 4 {
                paused.fits = None;
                let is_old = now.duration_since(paused.measured) >= REMEASURE;
                return is_old.then(|| {
                    paused.measured = now;
                    Change::Remeasure(self.capacity)
                });
            }
            let goes_on = now.duration_since(*paused.fits.get_or_insert(now)) >= NOTICE;
            if goes_on {
                (self.paused, self.resumed, self.before) = (None, Some(now), Some(self.capacity));
            }
            return goes_on.then_some(Change::Resumed);
        }
        if !self.is_known(now) || self.resumed.is_some_and(|at| now.duration_since(at) < GRACE) {
            return None;
        }
        if let Some(before) = self.before.take()
            && self.capacity < rate.min(before)
        {
            // If the connection is slow indeed, it falls again at once.
            self.capacity = before;
            return Some(Change::Remeasure(before));
        }
        if rate > self.capacity {
            self.excess += TICK;
            self.least = self.least.min(rate);
        } else {
            self.excess = self.excess.saturating_sub(TICK / 2);
            if self.excess.is_zero() {
                self.least = u64::MAX;
            }
        }
        if self.resumed.is_some_and(|at| now.duration_since(at) > LONGEST_PAUSE) {
            self.pause = PAUSE;
        }
        if self.excess < TOLERANCE {
            return None;
        }
        self.paused = Some(Paused { measured: now, until: now + self.pause, rate: self.least, fits: None });
        (self.excess, self.least) = (Duration::ZERO, u64::MAX);
        self.pause = (self.pause * 2).min(LONGEST_PAUSE);
        Some(Change::Paused)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEGABIT: u64 = 1_000_000;

    /// Lets time pass. Returns when the picture was paused or went on, in seconds.
    fn pass(link: &mut Downlink, now: &mut Instant, seconds: u64, rate: u64) -> Vec<u64> {
        let start = *now;
        let ticks = seconds * 1000 / TICK.as_millis() as u64;
        let mut changes = vec![];
        for _ in 0..ticks {
            *now += TICK;
            if matches!(link.tick(*now, rate), Some(Change::Paused | Change::Resumed)) {
                changes.push((*now - start).as_secs());
            }
        }
        changes
    }

    #[test]
    fn a_stream_that_is_too_much_is_paused_until_it_fits() {
        let mut now = Instant::now();
        let mut link = Downlink::new(now);
        link.capacity = MEGABIT;
        assert_eq!(link.limit(now), None);
        assert_eq!(pass(&mut link, &mut now, 10, 2 * MEGABIT), [7]);
        assert!(link.is_paused() && link.limit(now).is_none());
        // Still slow. Then it is faster, although not fast enough for what others get now.
        assert!(pass(&mut link, &mut now, 30, 8 * MEGABIT).is_empty());
        link.capacity = 3 * MEGABIT;
        // The sender hears what this viewer can take before the picture goes on.
        assert!(pass(&mut link, &mut now, 1, 8 * MEGABIT).is_empty());
        assert_eq!((link.is_paused(), link.limit(now)), (true, Some(2_300_000)));
        assert_eq!(pass(&mut link, &mut now, 1, 3 * MEGABIT).len(), 1);
        assert_eq!((link.is_paused(), link.limit(now)), (false, Some(2_300_000)));
        link.capacity = 1000;
        assert_eq!(link.limit(now), Some(LEAST_LIMIT));
    }

    #[test]
    fn pauses_grow_while_they_do_not_help() {
        let mut now = Instant::now();
        let mut link = Downlink::new(now);
        let mut pauses = vec![];
        for _ in 0..5 {
            loop {
                link.capacity = MEGABIT;
                if link.tick(now, 2 * MEGABIT) == Some(Change::Paused) {
                    break;
                }
                now += TICK;
            }
            let from = now;
            link.capacity = 9 * MEGABIT;
            while link.tick(now, 2 * MEGABIT) != Some(Change::Resumed) {
                now += TICK;
            }
            pauses.push((now - from).as_secs());
        }
        assert_eq!(pauses, [6, 11, 21, 41, 61]);
        pass(&mut link, &mut now, 70, 2 * MEGABIT);
        assert_eq!(link.pause, PAUSE);
    }

    #[test]
    fn the_estimate_may_fall_when_the_picture_goes_on() {
        let mut now = Instant::now();
        let mut link = Downlink::new(now);
        link.capacity = MEGABIT;
        assert_eq!(pass(&mut link, &mut now, 8, 2 * MEGABIT).len(), 1);
        link.capacity = 4 * MEGABIT;
        while link.is_paused() {
            link.tick(now, 2 * MEGABIT);
            now += TICK;
        }
        // The sender still hears of it at once.
        link.capacity = MEGABIT / 2;
        assert!(pass(&mut link, &mut now, 2, 2 * MEGABIT).is_empty());
        assert_eq!(link.limit(now), Some(175_000));
        // Then it is measured anew, once, from what it was.
        assert!(pass(&mut link, &mut now, 20, 2 * MEGABIT).is_empty());
        assert_eq!(link.capacity, 4 * MEGABIT);
        // One that stays too slow is paused again.
        link.capacity = MEGABIT;
        assert_eq!(pass(&mut link, &mut now, 6, 2 * MEGABIT).len(), 1);
    }

    #[test]
    fn a_short_burst_is_forgiven() {
        let mut now = Instant::now();
        let mut link = Downlink::new(now);
        pass(&mut link, &mut now, 5, 0);
        for _ in 0..10 {
            assert!(pass(&mut link, &mut now, 2, 5 * MEGABIT).is_empty());
            assert!(pass(&mut link, &mut now, 5, MEGABIT).is_empty());
        }
    }

    #[test]
    fn the_meter_forgets() {
        let (mut meter, now) = (Meter::default(), Instant::now());
        meter.add(now, 250_000);
        meter.add(now + Duration::from_secs(1), 250_000);
        assert_eq!(meter.rate(now + Duration::from_secs(1)), 4 * MEGABIT);
        assert_eq!(meter.rate(now + Duration::from_millis(1500)), 2 * MEGABIT);
        assert_eq!(meter.rate(now + Duration::from_secs(9)), 0);
    }
}
