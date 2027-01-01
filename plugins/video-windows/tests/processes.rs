#![cfg(windows)]

use sleep_plugin_video_windows::processes::{Process, programs, roots, started};

fn process(id: u32, parent: u32, name: &str) -> Process {
    Process { id, parent, name: name.into() }
}

/// `steam` has started `game`, and the shell all others.
fn some() -> Vec<Process> {
    vec![
        process(1, 0, "explorer"),
        process(2, 1, "chrome"),
        process(3, 2, "chrome"),
        process(4, 1, "steam"),
        process(5, 4, "game"),
        process(6, 1, "terminal"),
        process(7, 6, "sleep"),
        // Its parent is gone, and the number belongs to a child now.
        process(8, 9, "odd"),
        process(9, 8, "odd"),
    ]
}

#[test]
fn programs_that_contain_us_are_left_out() {
    assert_eq!(programs(&some(), &[1, 2, 3, 5, 6, 7], 7, 1), ["chrome", "game"]);
    // Started by something else than the shell.
    assert_eq!(programs(&some(), &[1, 2], 4, 1), ["chrome"]);
}

#[test]
fn nothing_is_heard_twice() {
    let roots = |names: &[&str]| roots(&some(), &names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
    assert_eq!(roots(&["chrome"]), [2]);
    assert_eq!(roots(&["game", "steam"]), [4]);
    assert_eq!(roots(&["chrome", "game"]), [2, 5]);
    assert!(roots(&["gone"]).is_empty());
    let started = |names: &[&str]| started(&some(), &names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>());
    assert_eq!(started(&["game", "steam", "chrome", "gone"]), ["game"]);
    assert!(started(&["game", "chrome"]).is_empty());
}
