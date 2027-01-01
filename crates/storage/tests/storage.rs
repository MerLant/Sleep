use std::time::Duration;

use sleep_protocol::*;
use sleep_storage::{Error, Storage};

async fn open() -> (tempfile::TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open(&dir.path().join("t.db")).await.unwrap();
    (dir, storage)
}

#[tokio::test]
async fn first_user_owns_then_invites_are_consumed() {
    let (_dir, s) = open().await;
    let owner = s.create_user("ann", "Ann", "h", None, false).await.unwrap();
    assert_eq!(owner.role, Role::Owner);
    assert!(matches!(s.create_user("bob", "Bob", "h", None, false).await, Err(Error::InviteRequired)));

    s.create_invite("code", owner.id, 1).await.unwrap();
    // A failed registration must not burn the invite.
    assert!(matches!(s.create_user("ANN", "x", "h", Some("code"), false).await, Err(Error::UsernameTaken)));
    assert_eq!(s.create_user("bob", "Bob", "h", Some("code"), false).await.unwrap().role, Role::Member);
    assert!(matches!(s.create_user("eve", "E", "h", Some("code"), false).await, Err(Error::InviteRequired)));
}

#[tokio::test]
async fn expired_sessions_do_not_authenticate() {
    let (_dir, s) = open().await;
    let u = s.create_user("ann", "Ann", "h", None, false).await.unwrap();
    s.create_session(b"live", u.id, Duration::from_secs(60)).await.unwrap();
    s.create_session(b"dead", u.id, Duration::ZERO).await.unwrap();
    assert_eq!(s.session_user(b"live").await.unwrap(), u);
    assert!(matches!(s.session_user(b"dead").await, Err(Error::NotFound)));
    s.delete_session(b"live").await.unwrap();
    assert!(matches!(s.session_user(b"live").await, Err(Error::NotFound)));
}

#[tokio::test]
async fn messages_page_backwards_and_cascade() {
    let (_dir, s) = open().await;
    let u = s.create_user("ann", "Ann", "h", None, false).await.unwrap();
    let c = s.create_channel("x", ChannelKind::Text).await.unwrap();
    for i in 0..5 {
        s.create_message(c.id, u.id, &i.to_string()).await.unwrap();
    }
    let text = |m: &[Message]| m.iter().map(|m| m.content.clone()).collect::<String>();
    let last = s.messages(c.id, None, 2).await.unwrap();
    assert_eq!(text(&last), "34");
    assert_eq!(text(&s.messages(c.id, Some(last[0].id), 10).await.unwrap()), "012");
    s.delete_channel(c.id).await.unwrap();
    assert!(matches!(s.message(last[0].id).await, Err(Error::NotFound)));
}
