use sleep_watch_common::clock::Clock;

const SECOND: i64 = 1_000_000_000;
const FRAME: i64 = SECOND / 60;

#[test]
fn jitter_is_hidden() {
    let mut clock = Clock::default();
    let jitter = [0, 9, 3, 14, 1, 20, 6, 0, 17, 2].map(|ms| ms * 1_000_000);
    let due: Vec<_> = (0..600)
        .map(|n| clock.due(n * FRAME, 5 * SECOND + n * FRAME + jitter[n as usize % 10]).expect("in time"))
        .collect();
    for pair in due.windows(2) {
        assert!((pair[1] - pair[0] - FRAME).abs() < 2_000_000, "{}", pair[1] - pair[0]);
    }
}

#[test]
fn late_pictures_are_shown_at_once_and_a_longer_way_is_learnt() {
    let mut clock = Clock::default();
    assert_eq!(clock.due(0, SECOND), Some(SECOND + Clock::DELAY));
    assert_eq!(clock.due(FRAME, SECOND + FRAME + 60_000_000), None);
    // From now on everything takes 60 ms longer.
    let on_time = |n: i64| clock.due(n * FRAME, SECOND + n * FRAME + 60_000_000).is_some();
    let late = (2..1200).map(on_time).filter(|on_time| !on_time).count();
    assert!((60..300).contains(&late), "{late}");
}

#[test]
fn a_stream_may_pause_or_start_anew() {
    let mut clock = Clock::default();
    clock.due(1000 * SECOND, 5 * SECOND);
    // Still for a minute.
    assert_eq!(clock.due(1060 * SECOND, 65 * SECOND), Some(65 * SECOND + Clock::DELAY));
    assert_eq!(clock.due(0, 66 * SECOND), Some(66 * SECOND + Clock::DELAY));
    assert_eq!(clock.due(FRAME, 66 * SECOND + FRAME), Some(66 * SECOND + FRAME + Clock::DELAY));
}
