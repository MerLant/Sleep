use sleep_video_common::annexb::nals;

#[test]
fn splits_mixed_start_codes() {
    let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 0, 0, 3, 1, 9];
    let got: Vec<_> = nals(&data).collect();
    assert_eq!(got, [&[0x67, 1, 2][..], &[0x68, 3], &[0x65, 0, 0, 3, 1, 9]]);
    assert_eq!(nals(&[1, 2, 3]).count(), 0);
    assert_eq!(nals(&[]).count(), 0);
    assert_eq!(nals(&[0, 0, 1]).count(), 0);
}
