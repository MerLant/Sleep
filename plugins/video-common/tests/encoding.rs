use sleep_video_common::encoding::fit;

#[test]
fn fit_keeps_aspect_and_evenness() {
    assert_eq!(fit(3024, 1964, 1920, 1080), (1662, 1080));
    assert_eq!(fit(1280, 720, 1920, 1080), (1280, 720));
    assert_eq!(fit(1281, 721, 1920, 1080), (1282, 722));
}
