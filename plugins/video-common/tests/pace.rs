use std::time::{Duration, Instant};

use sleep_video_common::capture::Request;
use sleep_video_common::pace::Pace;

const HD: (u32, u32) = (1920, 1080);

fn pace(fps: u32, adaptive: bool) -> Pace {
    let source = String::new();
    let (max_width, max_height) = HD;
    Pace::new(&Request { source, max_width, max_height, fps, adaptive, options: Default::default() })
}

#[test]
fn fewer_bits_mean_fewer_frames() {
    let rate = |fps, size, bitrate| {
        let mut pace = pace(fps, true);
        pace.adapt(Instant::now(), size, bitrate);
        pace.fps()
    };
    let rates = |fps, size| [8, 4, 2, 1].map(|megabits| rate(fps, size, megabits * 1_000_000));
    assert_eq!(rates(60, HD), [60, 30, 20, 15]);
    assert_eq!(rates(30, HD), [30, 30, 15, 15]);
    // Small pictures need little, and what is slow already stays as it is.
    assert_eq!(rates(60, (640, 360)), [60; 4]);
    assert_eq!(rates(10, HD), [10; 4]);
    // Whatever is chosen can be reached.
    assert_eq!(rate(240, (3840, 2160), 33_000_000), 240);
}

#[test]
fn the_rate_falls_at_once_and_rises_later() {
    let (mut pace, start) = (pace(60, true), Instant::now());
    let mut at = |ms, megabits: u32| {
        pace.adapt(start + Duration::from_millis(ms), HD, megabits * 1_000_000);
        pace.fps()
    };
    assert_eq!([at(0, 8), at(10, 2), at(20, 8), at(1900, 8)], [60, 20, 20, 20]);
    // A short drop starts the wait anew.
    assert_eq!([at(1950, 2), at(2100, 8), at(4000, 8), at(4100, 8)], [20, 20, 20, 60]);

    let mut fixed = self::pace(60, false);
    fixed.adapt(start, HD, 500_000);
    assert_eq!(fixed.fps(), 60);
}

#[test]
fn skipped_frames_leave_even_gaps() {
    let start = Instant::now();
    for (megabits, every) in [(8, 1), (4, 2), (2, 3), (1, 4)] {
        let mut pace = pace(60, true);
        pace.adapt(start, HD, megabits * 1_000_000);
        // They come up to 5 ms late.
        let at = |n: u64| start + Duration::from_micros(n * 16_667 + n * 7 % 6 * 1000);
        let sent: Vec<_> = (0..120).filter(|n| pace.takes(at(*n))).collect();
        assert_eq!(sent, (0..120).step_by(every).collect::<Vec<_>>(), "{megabits} Mbit/s");
        // Then the picture moves again after a while.
        let later = start + Duration::from_secs(9);
        assert!(pace.takes(later));
        assert_eq!(pace.takes(later + Duration::from_millis(16)), every == 1);
    }
}
