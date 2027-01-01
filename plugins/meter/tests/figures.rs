use sleep_plugin_meter::figures::{fullness, number};

#[test]
fn numbers_are_short() {
    assert_eq!([0.034, 0.996, 3.24, 12.3].map(number), ["0,03", "1,0", "3,2", "12"]);
}

#[test]
fn quiet_sounds_are_seen_as_well() {
    assert_eq!([1.0, 0.0316, 0.0].map(|p| (fullness(p) * 10.0).round()), [10.0, 5.0, 0.0]);
}
