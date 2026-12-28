//! Password hashing and opaque session tokens. No storage, no HTTP.

use std::sync::{Arc, LazyLock};

use argon2::Argon2;
use argon2::password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("username must be 2-32 characters: latin letters, digits, '_', '-' or '.'")]
    BadUsername,
    #[error("password must be 8-256 bytes long")]
    BadPassword,
    #[error("password hashing failed")]
    Hash,
}

/// Each Argon2id run takes about 19 MiB. Two at a time keeps a login burst
/// from blowing the server's memory target.
static HASHERS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));

/// Checked against when the user does not exist, so both cases cost the same
/// and response time does not reveal which usernames are registered.
static DUMMY_HASH: LazyLock<String> = LazyLock::new(|| hash_blocking("dummy-password").unwrap_or_default());

fn hash_blocking(password: &str) -> Result<String, Error> {
    Argon2::default().hash_password(password.as_bytes()).map(|h| h.to_string()).map_err(|_| Error::Hash)
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, Error> {
    let permit = HASHERS.clone().acquire_owned().await.map_err(|_| Error::Hash)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        f()
    })
    .await
    .map_err(|_| Error::Hash)
}

pub fn validate(username: &str, password: &str) -> Result<(), Error> {
    let ok = (2..=32).contains(&username.len())
        && username.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if !ok {
        return Err(Error::BadUsername);
    }
    if !(8..=256).contains(&password.len()) {
        return Err(Error::BadPassword);
    }
    Ok(())
}

pub async fn hash_password(password: String) -> Result<String, Error> {
    blocking(move || hash_blocking(&password)).await?
}

/// `hash` is `None` when the account does not exist; the result is then
/// always `false`, after the same amount of work.
pub async fn verify_password(password: String, hash: Option<String>) -> Result<bool, Error> {
    blocking(move || {
        let known = hash.is_some();
        let hash = hash.unwrap_or_else(|| DUMMY_HASH.clone());
        let parsed = PasswordHash::new(&hash).map_err(|_| Error::Hash)?;
        Ok(Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok() && known)
    })
    .await?
}

fn random_hex<const N: usize>() -> Result<String, Error> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|_| Error::Hash)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// 256 bits of entropy, so a plain SHA-256 is enough for storage.
pub fn new_token() -> Result<String, Error> {
    random_hex::<32>()
}

pub fn new_invite_code() -> Result<String, Error> {
    random_hex::<8>()
}

pub fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
