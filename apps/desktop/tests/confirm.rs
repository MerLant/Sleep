use sleep_desktop::confirm::Confirm;

#[test]
fn only_a_second_click_on_the_same_action_confirms_it() {
    let mut pending = Confirm::default();
    assert!(!pending.confirmed("delete"));
    assert!(!pending.confirmed("remove"));
    assert!(!pending.confirmed("delete"));
    assert!(pending.asks(&"delete") && !pending.asks(&"remove"));
    assert!(pending.confirmed("delete"));
    assert_eq!(pending.waiting(), None);
}

#[test]
fn a_cancelled_action_has_to_be_asked_about_again() {
    let mut pending = Confirm::default();
    assert!(!pending.cancel());
    pending.ask("move");
    pending.ask("move");
    assert_eq!(pending.waiting(), Some(&"move"));
    assert!(pending.cancel());
    assert!(!pending.confirmed("move"));
}
