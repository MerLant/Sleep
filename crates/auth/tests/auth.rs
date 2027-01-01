use sleep_auth::*;

#[tokio::test]
async fn password_round_trip() {
    let hash = hash_password("correct horse".into()).await.unwrap();
    assert!(hash.starts_with("$argon2id$"));
    assert!(verify_password("correct horse".into(), Some(hash.clone())).await.unwrap());
    assert!(!verify_password("wrong".into(), Some(hash)).await.unwrap());
    assert!(!verify_password("dummy-password".into(), None).await.unwrap());
}

#[test]
fn validation() {
    assert!(validate("ann_1", "12345678").is_ok());
    assert!(matches!(validate("a", "12345678"), Err(Error::BadUsername)));
    assert!(matches!(validate("a b", "12345678"), Err(Error::BadUsername)));
    assert!(matches!(validate("ann", "short"), Err(Error::BadPassword)));
}
