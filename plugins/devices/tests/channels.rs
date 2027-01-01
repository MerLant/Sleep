use sleep_plugin_devices::channels::{Downmix, spread};

#[test]
fn stereo_fits_any_number_of_speakers() {
    let on = |n| {
        let mut frame = vec![9.0f32; n];
        spread([0.5, 0.25], &mut frame);
        frame
    };
    assert_eq!((on(1), on(2)), (vec![0.375], vec![0.5, 0.25]));
    assert_eq!(on(4), [0.5, 0.25, 0.375, 0.375]);
}

#[test]
fn a_single_live_channel_keeps_its_level() {
    let mut one = Downmix::default();
    let mut both = Downmix::default();
    for _ in 0..1000 {
        one.mix(0.0001, 0.5);
        both.mix(0.4, 0.5);
    }
    assert_eq!(one.mix(0.0001, 0.5), 0.5);
    assert_eq!(both.mix(0.4, 0.5), 0.45);
}
