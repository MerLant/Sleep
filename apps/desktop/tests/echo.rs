use sleep_desktop::echo::Echo;

#[test]
fn a_late_answer_does_not_undo_what_the_user_types() {
    let mut echo = Echo::new(String::new());
    assert!(echo.send("a".into()) && echo.send("ab".into()) && echo.send("abc".into()));
    assert!(!echo.says(&"ab".into()));
    assert!(!echo.says(&"abc".into()));
    // The plugin empties the field; that is no news to it.
    assert!(echo.says(&String::new()));
    assert!(!echo.send(String::new()));
    // One that never answers cannot disturb.
    assert!(echo.send("x".into()));
    assert!(!echo.says(&String::new()));
}

#[test]
fn the_plugin_may_want_something_else() {
    let mut echo = Echo::new(1);
    assert!(echo.send(20));
    assert!(echo.says(&10), "it allows no more than ten");
    assert!(echo.send(20), "the user tries again");
}
