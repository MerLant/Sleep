//! Whether the connection of a viewer can take the videos they have subscribed to.
//!
//! Every video goes to all its viewers as it is. Its sender lowers the bitrate for the slowest
//! of them, but only so far. Who cannot take even that gets no picture for a while.
//!
//! Several videos share a connection equally. If they are too much even so, the one that was
//! asked for last is paused first.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How often everything here is looked at.
pub const TICK: Duration = Duration::from_millis(250);
/// By which a video is known here.
pub type TrackId = u64;
/// What a connection is taken for until something has been sent over it. Packets are not
/// sent much faster than that, so a low one would delay the first picture for everybody.
pub const FIRST_GUESS: u64 = 10_000_000;
/// The estimate needs some probes before it means anything. Also when the picture goes on
/// after a pause: see [`Downlink::before`].
const GRACE: Duration = Duration::from_secs(3);
/// Looked for on every connection, whatever is sent now: the picture may begin to move.
const PLENTY: u64 = 10_000_000;
/// For all that is no video.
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

/// Whether one video fits into what the ones before it leave.
struct Fit {
    since: Instant,
    resumed: Option<Instant>,
    /// The estimate from when the picture went on, until it has settled. The keyframe is a
    /// burst after almost nothing, for which the estimate may fall far below what the
    /// connection takes, and need many seconds to grow again.
    before: Option<u64>,
    /// For how long the video has been too much, less the time it was not.
    excess: Duration,
    /// The lowest rate in that time: the sender has done what it could.
    least: u64,
    paused: Option<Paused>,
    /// How long the next pause is.
    pause: Duration,
}

impl Fit {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            resumed: None,
            before: None,
            excess: Duration::ZERO,
            least: u64::MAX,
            paused: None,
            pause: PAUSE,
        }
    }

    fn is_known(&self, now: Instant) -> bool {
        now.duration_since(self.since) >= GRACE
    }

    /// Whether there have to be bits for it: it is sent, or about to be.
    fn counts(&self) -> bool {
        self.paused.as_ref().is_none_or(|p| p.fits.is_some())
    }

    /// `rate` is that of the video, `others` that of those which come first.
    fn tick(&mut self, now: Instant, capacity: u64, rate: u64, others: u64) -> Option<Change> {
        if let Some(paused) = &mut self.paused {
            if now < paused.until || capacity < rate.min(paused.rate) * 5 / 4 + others {
                paused.fits = None;
                let is_old = now.duration_since(paused.measured) >= REMEASURE;
                return is_old.then(|| {
                    paused.measured = now;
                    Change::Remeasure(capacity)
                });
            }
            let goes_on = now.duration_since(*paused.fits.get_or_insert(now)) >= NOTICE;
            if goes_on {
                (self.paused, self.resumed, self.before) = (None, Some(now), Some(capacity));
            }
            return goes_on.then_some(Change::Resumed);
        }
        if !self.is_known(now) || self.resumed.is_some_and(|at| now.duration_since(at) < GRACE) {
            return None;
        }
        let needed = rate + others;
        if let Some(before) = self.before.take()
            && capacity < needed.min(before)
        {
            // If the connection is slow indeed, it falls again at once.
            return Some(Change::Remeasure(before));
        }
        if needed > capacity {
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

/// The connection of one viewer.
pub struct Downlink {
    /// Estimated, bits per second.
    pub capacity: u64,
    /// In the order in which they were asked for.
    videos: Vec<(TrackId, Fit)>,
}

impl Downlink {
    pub fn new() -> Self {
        Self { capacity: FIRST_GUESS, videos: vec![] }
    }

    /// These are wanted now, the most important one first. Nothing changes for those that were
    /// before.
    pub fn subscribe(&mut self, videos: &[TrackId], now: Instant) {
        let mut old = std::mem::take(&mut self.videos);
        let known = |id: &TrackId| {
            let i = old.iter().position(|(o, _)| o == id);
            i.map_or_else(|| (*id, Fit::new(now)), |i| old.swap_remove(i))
        };
        self.videos = videos.iter().map(known).collect();
    }

    fn fit(&self, video: TrackId) -> Option<&Fit> {
        self.videos.iter().find(|(id, _)| *id == video).map(|(_, fit)| fit)
    }

    pub fn is_paused(&self, video: TrackId) -> bool {
        self.fit(video).is_some_and(|f| f.paused.is_some())
    }

    /// Bits per second that the estimate should look for.
    pub fn wanted(&self, now: Instant, rate: impl Fn(TrackId) -> u64) -> u64 {
        if self.videos.is_empty() {
            return 0;
        }
        let most = PLENTY.max(self.videos.iter().map(|(id, _)| rate(*id)).sum::<u64>() * 2);
        // Probes go beyond that. Too far, and voices on a slow connection would suffer.
        let is_known = self.videos.iter().all(|(_, f)| f.is_known(now));
        if is_known { (self.capacity * 3 / 2).min(most) } else { most }
    }

    /// What this video may have at most for this viewer. `None` if that does not matter.
    pub fn limit(&self, video: TrackId, now: Instant) -> Option<u64> {
        self.fit(video).filter(|f| f.is_known(now) && f.counts())?;
        let sharing = self.videos.iter().filter(|(_, f)| f.counts()).count() as u64;
        Some(((self.capacity * 85 / 100).saturating_sub(SOUND) / sharing).max(LEAST_LIMIT))
    }

    /// To be called every [`TICK`] with the rates of the videos.
    pub fn tick(&mut self, now: Instant, rate: impl Fn(TrackId) -> u64) -> Vec<(TrackId, Change)> {
        let mut others = 0;
        let mut changes = vec![];
        for (id, fit) in &mut self.videos {
            let rate = rate(*id);
            if let Some(change) = fit.tick(now, self.capacity, rate, others) {
                if let Change::Remeasure(from) = change {
                    self.capacity = from;
                }
                changes.push((*id, change));
            }
            if fit.paused.is_none() {
                others += rate;
            }
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEGABIT: u64 = 1_000_000;
    const VIDEO: TrackId = 7;

    fn watching(videos: &[TrackId], now: Instant) -> Downlink {
        let mut link = Downlink::new();
        link.subscribe(videos, now);
        link
    }

    fn tick(link: &mut Downlink, now: Instant, rate: u64) -> Option<Change> {
        link.tick(now, |_| rate).pop().map(|(_, change)| change)
    }

    /// Lets time pass. Returns when the picture was paused or went on, in seconds.
    fn pass(link: &mut Downlink, now: &mut Instant, seconds: u64, rate: u64) -> Vec<u64> {
        let start = *now;
        let ticks = seconds * 1000 / TICK.as_millis() as u64;
        let mut changes = vec![];
        for _ in 0..ticks {
            *now += TICK;
            if matches!(tick(link, *now, rate), Some(Change::Paused | Change::Resumed)) {
                changes.push((*now - start).as_secs());
            }
        }
        changes
    }

    #[test]
    fn a_stream_that_is_too_much_is_paused_until_it_fits() {
        let mut now = Instant::now();
        let mut link = watching(&[VIDEO], now);
        link.capacity = MEGABIT;
        assert_eq!(link.limit(VIDEO, now), None);
        assert_eq!(pass(&mut link, &mut now, 10, 2 * MEGABIT), [7]);
        assert!(link.is_paused(VIDEO) && link.limit(VIDEO, now).is_none());
        // Still slow. Then it is faster, although not fast enough for what others get now.
        assert!(pass(&mut link, &mut now, 30, 8 * MEGABIT).is_empty());
        link.capacity = 3 * MEGABIT;
        // The sender hears what this viewer can take before the picture goes on.
        assert!(pass(&mut link, &mut now, 1, 8 * MEGABIT).is_empty());
        assert_eq!((link.is_paused(VIDEO), link.limit(VIDEO, now)), (true, Some(2_300_000)));
        assert_eq!(pass(&mut link, &mut now, 1, 3 * MEGABIT).len(), 1);
        assert_eq!((link.is_paused(VIDEO), link.limit(VIDEO, now)), (false, Some(2_300_000)));
        link.capacity = 1000;
        assert_eq!(link.limit(VIDEO, now), Some(LEAST_LIMIT));
    }

    #[test]
    fn pauses_grow_while_they_do_not_help() {
        let mut now = Instant::now();
        let mut link = watching(&[VIDEO], now);
        let mut pauses = vec![];
        for _ in 0..5 {
            loop {
                link.capacity = MEGABIT;
                if tick(&mut link, now, 2 * MEGABIT) == Some(Change::Paused) {
                    break;
                }
                now += TICK;
            }
            let from = now;
            link.capacity = 9 * MEGABIT;
            while tick(&mut link, now, 2 * MEGABIT) != Some(Change::Resumed) {
                now += TICK;
            }
            pauses.push((now - from).as_secs());
        }
        assert_eq!(pauses, [6, 11, 21, 41, 61]);
        pass(&mut link, &mut now, 70, 2 * MEGABIT);
        assert_eq!(link.fit(VIDEO).unwrap().pause, PAUSE);
    }

    #[test]
    fn the_estimate_may_fall_when_the_picture_goes_on() {
        let mut now = Instant::now();
        let mut link = watching(&[VIDEO], now);
        link.capacity = MEGABIT;
        assert_eq!(pass(&mut link, &mut now, 8, 2 * MEGABIT).len(), 1);
        link.capacity = 4 * MEGABIT;
        while link.is_paused(VIDEO) {
            tick(&mut link, now, 2 * MEGABIT);
            now += TICK;
        }
        // The sender still hears of it at once.
        link.capacity = MEGABIT / 2;
        assert!(pass(&mut link, &mut now, 2, 2 * MEGABIT).is_empty());
        assert_eq!(link.limit(VIDEO, now), Some(175_000));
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
        let mut link = watching(&[VIDEO], now);
        pass(&mut link, &mut now, 5, 0);
        for _ in 0..10 {
            assert!(pass(&mut link, &mut now, 2, 5 * MEGABIT).is_empty());
            assert!(pass(&mut link, &mut now, 5, MEGABIT).is_empty());
        }
    }

    #[test]
    fn videos_share_a_connection_and_the_last_one_waits() {
        let mut now = Instant::now();
        let (first, last) = (1, 2);
        let mut link = watching(&[first], now);
        link.capacity = 4 * MEGABIT;
        now += GRACE;
        assert_eq!(link.limit(first, now), Some(3_150_000));
        link.subscribe(&[first, last], now);
        // Known already, and it has to make room at once.
        assert_eq!((link.limit(first, now), link.limit(last, now)), (Some(1_575_000), None));
        let mut run = |link: &mut Downlink, seconds: u64, rate: u64| {
            let mut changes = vec![];
            for _ in 0..seconds * 4 {
                now += TICK;
                changes.extend(link.tick(now, |_| rate));
            }
            (changes, link.limit(first, now), link.limit(last, now))
        };
        // Both fit, as their senders do what they are told.
        assert_eq!(run(&mut link, 20, 3 * MEGABIT / 2), (vec![], Some(1_575_000), Some(1_575_000)));
        // They cannot go that low: the first one has it all.
        assert_eq!(run(&mut link, 7, 3 * MEGABIT), (vec![(last, Change::Paused)], Some(3_150_000), None));
        assert!(!link.is_paused(first) && link.is_paused(last));
        // Alone, the other one fits.
        link.subscribe(&[last], Instant::now());
        assert_eq!(run(&mut link, 10, 3 * MEGABIT).0, [(last, Change::Resumed)]);
        link.subscribe(&[], Instant::now());
        assert_eq!(link.wanted(Instant::now(), |_| MEGABIT), 0);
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
