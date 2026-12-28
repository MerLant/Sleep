//! SQLite persistence. All SQL in the project lives in this file.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sleep_protocol::*;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not found")]
    NotFound,
    #[error("username is already taken")]
    UsernameTaken,
    #[error("a valid invite is required")]
    InviteRequired,
    #[error(transparent)]
    Db(sqlx::Error),
    #[error(transparent)]
    Migrate(#[from] sqlx::migrate::MigrateError),
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        match e {
            sqlx::Error::RowNotFound => Error::NotFound,
            e => Error::Db(e),
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Reads go through a pool; writes through a single connection, so writers
/// queue in the process instead of racing for SQLite's one write lock.
#[derive(Clone)]
pub struct Storage {
    read: SqlitePool,
    write: SqlitePool,
}

const USER: &str = "id, username, display_name, role";
const MESSAGE: &str = "id, channel_id, author_id, content, created_at, edited_at";

fn role_str(role: Role) -> &'static str {
    match role {
        Role::Member => "member",
        Role::Admin => "admin",
        Role::Owner => "owner",
    }
}

fn user(r: &SqliteRow) -> Result<User, sqlx::Error> {
    Ok(User {
        id: UserId(r.try_get("id")?),
        username: r.try_get("username")?,
        display_name: r.try_get("display_name")?,
        role: match r.try_get("role")? {
            "owner" => Role::Owner,
            "admin" => Role::Admin,
            _ => Role::Member,
        },
    })
}

fn channel(r: &SqliteRow) -> Result<Channel, sqlx::Error> {
    Ok(Channel {
        id: ChannelId(r.try_get("id")?),
        name: r.try_get("name")?,
        kind: if r.try_get::<&str, _>("kind")? == "voice" { ChannelKind::Voice } else { ChannelKind::Text },
        position: r.try_get("position")?,
    })
}

fn message(r: &SqliteRow) -> Result<Message, sqlx::Error> {
    Ok(Message {
        id: MessageId(r.try_get("id")?),
        channel_id: ChannelId(r.try_get("channel_id")?),
        author_id: UserId(r.try_get("author_id")?),
        content: r.try_get("content")?,
        created_at: r.try_get("created_at")?,
        edited_at: r.try_get("edited_at")?,
    })
}

impl Storage {
    pub async fn open(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let write = SqlitePoolOptions::new().max_connections(1).connect_with(options.clone()).await?;
        sqlx::migrate!("../../migrations").run(&write).await?;
        let read = SqlitePoolOptions::new().max_connections(4).connect_with(options.read_only(true)).await?;
        Ok(Self { read, write })
    }

    // ---- users ----

    /// Creates an account. The very first one becomes the owner and needs no
    /// invite; the check, the invite use and the insert are one transaction.
    pub async fn create_user(
        &self,
        username: &str,
        display_name: &str,
        password_hash: &str,
        invite: Option<&str>,
        open_registration: bool,
    ) -> Result<User> {
        let mut tx = self.write.begin().await?;
        let first: bool = sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM users)").fetch_one(&mut *tx).await?;
        if !first && !open_registration {
            let used = sqlx::query("UPDATE invites SET uses_left = uses_left - 1 WHERE code = ? AND uses_left > 0")
                .bind(invite.unwrap_or_default())
                .execute(&mut *tx)
                .await?;
            if used.rows_affected() == 0 {
                return Err(Error::InviteRequired);
            }
        }
        let role = if first { Role::Owner } else { Role::Member };
        let id = sqlx::query(
            "INSERT INTO users (username, display_name, password_hash, role, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(username)
        .bind(display_name)
        .bind(password_hash)
        .bind(role_str(role))
        .bind(now_ms())
        .execute(&mut *tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(d) if d.is_unique_violation() => Error::UsernameTaken,
            _ => e.into(),
        })?
        .last_insert_rowid();
        tx.commit().await?;
        Ok(User { id: UserId(id), username: username.into(), display_name: display_name.into(), role })
    }

    /// The user together with the stored password hash.
    pub async fn credentials(&self, username: &str) -> Result<(User, String)> {
        let row = sqlx::query("SELECT id, username, display_name, role, password_hash FROM users WHERE username = ?")
            .bind(username)
            .fetch_one(&self.read)
            .await?;
        Ok((user(&row)?, row.try_get("password_hash")?))
    }

    pub async fn user(&self, id: UserId) -> Result<User> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {USER} FROM users WHERE id = ?")))
            .bind(id.0)
            .fetch_one(&self.read)
            .await?;
        Ok(user(&row)?)
    }

    pub async fn users(&self) -> Result<Vec<User>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {USER} FROM users ORDER BY id")))
            .fetch_all(&self.read)
            .await?;
        Ok(rows.iter().map(user).collect::<Result<_, _>>()?)
    }

    pub async fn set_role(&self, id: UserId, role: Role) -> Result<User> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE users SET role = ? WHERE id = ? RETURNING {USER}")))
            .bind(role_str(role))
            .bind(id.0)
            .fetch_one(&self.write)
            .await?;
        Ok(user(&row)?)
    }

    // ---- sessions and invites ----

    pub async fn create_session(&self, token_hash: &[u8], user_id: UserId, ttl: Duration) -> Result<()> {
        let now = now_ms();
        // Opportunistic cleanup keeps the table bounded without a background job.
        sqlx::query("DELETE FROM sessions WHERE expires_at <= ?").bind(now).execute(&self.write).await?;
        sqlx::query("INSERT INTO sessions (token_hash, user_id, expires_at) VALUES (?, ?, ?)")
            .bind(token_hash)
            .bind(user_id.0)
            .bind(now + ttl.as_millis() as i64)
            .execute(&self.write)
            .await?;
        Ok(())
    }

    pub async fn session_user(&self, token_hash: &[u8]) -> Result<User> {
        let row = sqlx::query(
            "SELECT u.id, u.username, u.display_name, u.role FROM sessions s JOIN users u ON u.id = s.user_id
             WHERE s.token_hash = ? AND s.expires_at > ?",
        )
        .bind(token_hash)
        .bind(now_ms())
        .fetch_one(&self.read)
        .await?;
        Ok(user(&row)?)
    }

    pub async fn delete_session(&self, token_hash: &[u8]) -> Result<()> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?").bind(token_hash).execute(&self.write).await?;
        Ok(())
    }

    pub async fn create_invite(&self, code: &str, by: UserId, uses: i64) -> Result<Invite> {
        sqlx::query("INSERT INTO invites (code, created_by, uses_left) VALUES (?, ?, ?)")
            .bind(code)
            .bind(by.0)
            .bind(uses)
            .execute(&self.write)
            .await?;
        Ok(Invite { code: code.into(), uses_left: uses })
    }

    // ---- channels ----

    pub async fn channels(&self) -> Result<Vec<Channel>> {
        let rows = sqlx::query("SELECT id, name, kind, position FROM channels ORDER BY position, id")
            .fetch_all(&self.read)
            .await?;
        Ok(rows.iter().map(channel).collect::<Result<_, _>>()?)
    }

    pub async fn channel(&self, id: ChannelId) -> Result<Channel> {
        let row = sqlx::query("SELECT id, name, kind, position FROM channels WHERE id = ?")
            .bind(id.0)
            .fetch_one(&self.read)
            .await?;
        Ok(channel(&row)?)
    }

    pub async fn create_channel(&self, name: &str, kind: ChannelKind) -> Result<Channel> {
        let row = sqlx::query(
            "INSERT INTO channels (name, kind, position)
             VALUES (?, ?, (SELECT COALESCE(MAX(position), -1) + 1 FROM channels))
             RETURNING id, name, kind, position",
        )
        .bind(name)
        .bind(match kind {
            ChannelKind::Text => "text",
            ChannelKind::Voice => "voice",
        })
        .fetch_one(&self.write)
        .await?;
        Ok(channel(&row)?)
    }

    pub async fn rename_channel(&self, id: ChannelId, name: &str) -> Result<Channel> {
        let row = sqlx::query("UPDATE channels SET name = ? WHERE id = ? RETURNING id, name, kind, position")
            .bind(name)
            .bind(id.0)
            .fetch_one(&self.write)
            .await?;
        Ok(channel(&row)?)
    }

    pub async fn delete_channel(&self, id: ChannelId) -> Result<()> {
        let done = sqlx::query("DELETE FROM channels WHERE id = ?").bind(id.0).execute(&self.write).await?;
        if done.rows_affected() == 0 { Err(Error::NotFound) } else { Ok(()) }
    }

    // ---- messages ----

    pub async fn create_message(&self, channel_id: ChannelId, author_id: UserId, content: &str) -> Result<Message> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO messages (channel_id, author_id, content, created_at) VALUES (?, ?, ?, ?) RETURNING {MESSAGE}"
        )))
        .bind(channel_id.0)
        .bind(author_id.0)
        .bind(content)
        .bind(now_ms())
        .fetch_one(&self.write)
        .await?;
        Ok(message(&row)?)
    }

    pub async fn message(&self, id: MessageId) -> Result<Message> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!("SELECT {MESSAGE} FROM messages WHERE id = ?")))
            .bind(id.0)
            .fetch_one(&self.read)
            .await?;
        Ok(message(&row)?)
    }

    /// Up to `limit` messages older than `before`, oldest first.
    pub async fn messages(&self, channel_id: ChannelId, before: Option<MessageId>, limit: u32) -> Result<Vec<Message>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {MESSAGE} FROM messages WHERE channel_id = ? AND id < ? ORDER BY id DESC LIMIT ?"
        )))
        .bind(channel_id.0)
        .bind(before.map_or(i64::MAX, |m| m.0))
        .bind(limit)
        .fetch_all(&self.read)
        .await?;
        Ok(rows.iter().rev().map(message).collect::<Result<_, _>>()?)
    }

    pub async fn edit_message(&self, id: MessageId, content: &str) -> Result<Message> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE messages SET content = ?, edited_at = ? WHERE id = ? RETURNING {MESSAGE}"
        )))
        .bind(content)
        .bind(now_ms())
        .bind(id.0)
        .fetch_one(&self.write)
        .await?;
        Ok(message(&row)?)
    }

    pub async fn delete_message(&self, id: MessageId) -> Result<()> {
        sqlx::query("DELETE FROM messages WHERE id = ?").bind(id.0).execute(&self.write).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
