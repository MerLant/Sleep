#![cfg(windows)]

use sleep_plugin_video_windows::mix::{Queue, mix};

#[test]
fn a_silent_program_does_not_hold_up_another() {
    let mut queues = [Queue { samples: vec![0.25; 4], idle: 0 }, Queue { samples: vec![0.5; 6], idle: 0 }];
    assert_eq!(mix(&mut queues), [0.75; 4]);
    // The first one is late.
    queues[0].idle = 1;
    assert!(mix(&mut queues).is_empty());
    queues[0].idle = 4;
    assert_eq!(mix(&mut queues), [0.5; 2]);
    assert!(mix(&mut queues).is_empty());
}
