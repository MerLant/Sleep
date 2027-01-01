#![cfg(windows)]

use sleep_plugin_watch_windows::view::place;
use windows::Win32::Foundation::RECT;

#[test]
fn pictures_keep_their_proportions() {
    let at = |picture, window| {
        let RECT { left, top, right, bottom } = place(picture, window);
        (left, top, right, bottom)
    };
    assert_eq!(at((1920, 1080), (960, 540)), (0, 0, 960, 540));
    assert_eq!(at((1920, 1080), (960, 740)), (0, 100, 960, 640));
    assert_eq!(at((1000, 1000), (1920, 1080)), (420, 0, 1500, 1080));
    assert_eq!(at((1920, 1080), (1, 1)), (0, 0, 1, 1));
}
