use std::time::{Duration, Instant};

use sleep_media_sfu::downlink::*;

const MEGABIT: u64 = 1_000_000;
const VIDEO: TrackId = 7;

fn watching(videos: &[TrackId], now: Instant) -> Downlink {
    let mut link = Downlink::default();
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
    assert_eq!(link.limit(VIDEO, now), Some(100_000));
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
    // It went well for over a minute: the next one is short again.
    pass(&mut link, &mut now, 70, 2 * MEGABIT);
    link.capacity = MEGABIT;
    while !link.is_paused(VIDEO) {
        now += TICK;
        tick(&mut link, now, 2 * MEGABIT);
    }
    link.capacity = 9 * MEGABIT;
    assert_eq!(pass(&mut link, &mut now, 20, 2 * MEGABIT), [6]);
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
    now += Duration::from_secs(3);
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
