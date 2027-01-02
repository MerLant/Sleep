use sleep_protocol::*;

#[test]
fn role_changes_need_strictly_higher_rank() {
    use Role::*;
    assert!(Owner.can_change_role(Member, Admin));
    assert!(Owner.can_change_role(Admin, Member));
    assert!(!Admin.can_change_role(Member, Admin));
    assert!(!Admin.can_change_role(Owner, Member));
    assert!(!Owner.can_change_role(Member, Owner));
    assert!(!Member.can_change_role(Member, Member));
}

#[test]
fn tracks_differ_in_name_and_video_is_on_request() {
    let spec = |name: &str, codec, on_request| TrackSpec {
        group: None,
        name: name.into(),
        codec,
        on_request,
        note: String::new(),
    };
    let (audio, video) = (spec("a", Codec::Opus, false), spec("b", Codec::H264, true));
    assert!(TrackSpec::all_valid(&[audio.clone(), video]));
    assert!(!TrackSpec::all_valid(&[audio, spec("a", Codec::Opus, true)]));
    assert!(!TrackSpec::all_valid(&[spec("a", Codec::H264, false)]));
    // Whatever the codec.
    assert!(!TrackSpec::all_valid(&[spec("a", Codec::Vp9, true), spec("a", Codec::Av1, true)]));
    let noted = |size| TrackSpec { note: "x".repeat(size), ..spec("a", Codec::Opus, false) };
    assert!(TrackSpec::all_valid(&[noted(MAX_TRACK_NOTE)]) && !TrackSpec::all_valid(&[noted(MAX_TRACK_NOTE + 1)]));
    for name in [String::new(), "x".repeat(MAX_TRACK_NAME + 1)] {
        assert!(!TrackSpec::all_valid(&[spec(&name, Codec::Opus, false)]));
    }
    let many: Vec<_> = (0..=MAX_TRACKS).map(|n| spec(&n.to_string(), Codec::Opus, false)).collect();
    assert!(!TrackSpec::all_valid(&many) && TrackSpec::all_valid(&many[1..]));
}

#[test]
fn wire_format_is_tagged() {
    let json = serde_json::to_string(&ClientCommand::Typing { channel_id: ChannelId(7) }).unwrap();
    assert_eq!(json, r#"{"op":"typing","channel_id":7}"#);
    let back: ClientCommand = serde_json::from_str(r#"{"op":"voice_leave"}"#).unwrap();
    assert!(matches!(back, ClientCommand::VoiceLeave));
}
