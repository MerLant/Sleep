use sleep_plugin_devices::soft_clip;

#[test]
fn soft_clip_is_transparent_then_bounded() {
    assert_eq!(soft_clip(0.5), 0.5);
    assert!(soft_clip(4.0) <= 1.0 && soft_clip(-4.0) >= -1.0);
    assert!(soft_clip(0.9) < soft_clip(1.2));
}
