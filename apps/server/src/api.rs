use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Path, Query, State};
use axum::http::{StatusCode, header, request::Parts};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use dashmap::DashMap;
use metrics::counter;
use serde::Deserialize;
use sleep_protocol::*;
use tracing::error;

use crate::Shared;

pub fn router(app: Shared) -> Router {
    let v1 = Router::new()
        .route("/auth/register", post(register))
        .route("/auth/login", post(login))
        .route("/auth/logout", post(logout))
        .route("/me", get(me))
        .route("/users/{id}/role", patch(set_role))
        .route("/invites", post(create_invite))
        .route("/channels", post(create_channel))
        .route("/channels/{id}", patch(rename_channel).delete(delete_channel))
        .route("/channels/{id}/messages", get(list_messages).post(create_message))
        .route("/messages/{id}", patch(edit_message))
        .route("/messages/{id}", delete(delete_message))
        .route("/ws", get(crate::ws::upgrade))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(app);
    Router::new().route("/healthz", get(|| async { "ok" })).nest("/api/v1", v1)
}

// ---- errors ----

#[derive(Debug)]
pub struct Failure(StatusCode, Option<ErrorCode>, String);

type Result<T, E = Failure> = std::result::Result<T, E>;

impl Failure {
    fn new(status: StatusCode, code: Option<ErrorCode>, message: impl Into<String>) -> Self {
        Self(status, code, message.into())
    }
    fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, Some(ErrorCode::Forbidden), "not allowed")
    }
    fn internal(e: impl std::fmt::Display) -> Self {
        error!("request failed: {e}");
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, Some(ErrorCode::Internal), "internal error")
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.2, code: self.1 })).into_response()
    }
}

impl From<sleep_storage::Error> for Failure {
    fn from(e: sleep_storage::Error) -> Self {
        use sleep_storage::Error::*;
        let (status, code) = match e {
            NotFound => (StatusCode::NOT_FOUND, ErrorCode::NotFound),
            UsernameTaken => (StatusCode::CONFLICT, ErrorCode::UsernameTaken),
            InviteRequired => (StatusCode::FORBIDDEN, ErrorCode::InviteRequired),
            Db(_) | Migrate(_) => return Failure::internal(e),
        };
        Failure::new(status, Some(code), e.to_string())
    }
}

impl From<sleep_auth::Error> for Failure {
    fn from(e: sleep_auth::Error) -> Self {
        match e {
            sleep_auth::Error::Hash => Failure::internal(e),
            sleep_auth::Error::BadUsername => {
                Failure::new(StatusCode::BAD_REQUEST, Some(ErrorCode::BadUsername), e.to_string())
            }
            sleep_auth::Error::BadPassword => {
                Failure::new(StatusCode::BAD_REQUEST, Some(ErrorCode::BadPassword), e.to_string())
            }
        }
    }
}

// ---- authentication ----

/// Extractor: the request carries a valid `Authorization: Bearer` token.
pub struct Auth {
    pub user: User,
    pub token: [u8; 32],
}

impl FromRequestParts<Shared> for Auth {
    type Rejection = Failure;

    async fn from_request_parts(parts: &mut Parts, app: &Shared) -> Result<Self> {
        let unauthorized = || Failure::new(StatusCode::UNAUTHORIZED, Some(ErrorCode::Unauthorized), "not signed in");
        let token = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .ok_or_else(unauthorized)?;
        let token = sleep_auth::token_hash(token);
        match app.storage.session_user(&token).await {
            Ok(user) => Ok(Self { user, token }),
            Err(sleep_storage::Error::NotFound) => Err(unauthorized()),
            Err(e) => Err(e.into()),
        }
    }
}

/// Fixed-window limiter for the endpoints that cost an Argon2 run.
pub struct RateLimiter {
    limit: u32,
    window: Duration,
    hits: DashMap<IpAddr, (Instant, u32)>,
}

impl RateLimiter {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self { limit, window, hits: DashMap::new() }
    }

    fn check(&self, ip: IpAddr) -> Result<()> {
        let now = Instant::now();
        if self.hits.len() > 10_000 {
            self.hits.retain(|_, (start, _)| now - *start < self.window);
        }
        let mut hit = self.hits.entry(ip).or_insert((now, 0));
        if now - hit.0 >= self.window {
            *hit = (now, 0);
        }
        hit.1 += 1;
        if hit.1 > self.limit {
            counter!("auth_rate_limited_total").increment(1);
            return Err(Failure::new(
                StatusCode::TOO_MANY_REQUESTS,
                Some(ErrorCode::RateLimited),
                "too many attempts, try again in a minute",
            ));
        }
        Ok(())
    }
}

async fn open_session(app: &Shared, user: User) -> Result<Json<AuthResponse>> {
    let token = sleep_auth::new_token()?;
    app.storage.create_session(&sleep_auth::token_hash(&token), user.id, app.session_ttl).await?;
    Ok(Json(AuthResponse { token, user }))
}

async fn register(
    State(app): State<Shared>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    Json(body): Json<RegisterRequest>,
) -> Result<Json<AuthResponse>> {
    app.auth_limiter.check(from.ip())?;
    sleep_auth::validate(&body.username, &body.password)?;
    let display_name = match body.display_name.as_deref().map(str::trim) {
        None | Some("") => body.username.clone(),
        Some(name) => name_of(name, 48)?,
    };
    let hash = sleep_auth::hash_password(body.password).await?;
    let invite = body.invite.as_deref().map(str::trim);
    let user = app.storage.create_user(&body.username, &display_name, &hash, invite, app.open_registration).await?;
    app.hub.broadcast(&ServerEvent::UserUpdated { user: user.clone() });
    open_session(&app, user).await
}

async fn login(
    State(app): State<Shared>,
    ConnectInfo(from): ConnectInfo<SocketAddr>,
    Json(body): Json<LoginRequest>,
) -> Result<Json<AuthResponse>> {
    app.auth_limiter.check(from.ip())?;
    let (user, hash) = match app.storage.credentials(&body.username).await {
        Ok((user, hash)) => (Some(user), Some(hash)),
        Err(sleep_storage::Error::NotFound) => (None, None),
        Err(e) => return Err(e.into()),
    };
    let valid = sleep_auth::verify_password(body.password, hash).await?;
    match user {
        Some(user) if valid => open_session(&app, user).await,
        _ => Err(Failure::new(
            StatusCode::UNAUTHORIZED,
            Some(ErrorCode::WrongCredentials),
            "wrong username or password",
        )),
    }
}

async fn logout(State(app): State<Shared>, auth: Auth) -> Result<StatusCode> {
    app.storage.delete_session(&auth.token).await?;
    app.hub.close_token(&auth.token);
    Ok(StatusCode::NO_CONTENT)
}

async fn me(auth: Auth) -> Json<User> {
    Json(auth.user)
}

// ---- users and invites ----

async fn set_role(
    State(app): State<Shared>,
    auth: Auth,
    Path(id): Path<UserId>,
    Json(body): Json<SetRole>,
) -> Result<Json<User>> {
    let target = app.storage.user(id).await?;
    if !auth.user.role.can_change_role(target.role, body.role) {
        return Err(Failure::forbidden());
    }
    let user = app.storage.set_role(id, body.role).await?;
    app.hub.broadcast(&ServerEvent::UserUpdated { user: user.clone() });
    Ok(Json(user))
}

async fn create_invite(State(app): State<Shared>, auth: Auth) -> Result<Json<Invite>> {
    if !auth.user.role.can_invite() {
        return Err(Failure::forbidden());
    }
    Ok(Json(app.storage.create_invite(&sleep_auth::new_invite_code()?, auth.user.id, 1).await?))
}

// ---- channels ----

fn name_of(raw: &str, max: usize) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > max || name.chars().any(char::is_control) {
        return Err(Failure::new(
            StatusCode::BAD_REQUEST,
            Some(ErrorCode::BadName),
            format!("name must be 1-{max} printable characters"),
        ));
    }
    Ok(name.into())
}

fn manage_channels(auth: &Auth) -> Result<()> {
    if auth.user.role.can_manage_channels() { Ok(()) } else { Err(Failure::forbidden()) }
}

async fn create_channel(
    State(app): State<Shared>,
    auth: Auth,
    Json(body): Json<CreateChannel>,
) -> Result<Json<Channel>> {
    manage_channels(&auth)?;
    let channel = app.storage.create_channel(&name_of(&body.name, 48)?, body.kind).await?;
    app.hub.broadcast(&ServerEvent::ChannelCreated { channel: channel.clone() });
    Ok(Json(channel))
}

async fn rename_channel(
    State(app): State<Shared>,
    auth: Auth,
    Path(id): Path<ChannelId>,
    Json(body): Json<RenameChannel>,
) -> Result<Json<Channel>> {
    manage_channels(&auth)?;
    let channel = app.storage.rename_channel(id, &name_of(&body.name, 48)?).await?;
    app.hub.broadcast(&ServerEvent::ChannelUpdated { channel: channel.clone() });
    Ok(Json(channel))
}

async fn delete_channel(State(app): State<Shared>, auth: Auth, Path(id): Path<ChannelId>) -> Result<StatusCode> {
    manage_channels(&auth)?;
    app.storage.delete_channel(id).await?;
    app.hub.clear_channel(id);
    app.hub.broadcast(&ServerEvent::ChannelDeleted { channel_id: id });
    Ok(StatusCode::NO_CONTENT)
}

// ---- messages ----

#[derive(Deserialize)]
struct Page {
    before: Option<MessageId>,
    limit: Option<u32>,
}

fn content_of(body: MessageBody) -> Result<String> {
    let content = body.content.trim();
    if content.is_empty() || content.chars().count() > MAX_MESSAGE_CHARS {
        return Err(Failure::new(
            StatusCode::BAD_REQUEST,
            Some(ErrorCode::BadMessage),
            format!("a message must have 1-{MAX_MESSAGE_CHARS} characters"),
        ));
    }
    Ok(content.into())
}

async fn list_messages(
    State(app): State<Shared>,
    _auth: Auth,
    Path(id): Path<ChannelId>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<Message>>> {
    let limit = page.limit.unwrap_or(MESSAGE_PAGE).clamp(1, 100);
    Ok(Json(app.storage.messages(id, page.before, limit).await?))
}

async fn create_message(
    State(app): State<Shared>,
    auth: Auth,
    Path(id): Path<ChannelId>,
    Json(body): Json<MessageBody>,
) -> Result<Json<Message>> {
    let content = content_of(body)?;
    if app.storage.channel(id).await?.kind != ChannelKind::Text {
        return Err(Failure::new(
            StatusCode::BAD_REQUEST,
            Some(ErrorCode::NotTextChannel),
            "not a text channel",
        ));
    }
    let message = app.storage.create_message(id, auth.user.id, &content).await?;
    counter!("messages_created_total").increment(1);
    app.hub.broadcast(&ServerEvent::MessageCreated { message: message.clone() });
    Ok(Json(message))
}

async fn edit_message(
    State(app): State<Shared>,
    auth: Auth,
    Path(id): Path<MessageId>,
    Json(body): Json<MessageBody>,
) -> Result<Json<Message>> {
    // Moderators may delete someone else's words, never rewrite them.
    if app.storage.message(id).await?.author_id != auth.user.id {
        return Err(Failure::forbidden());
    }
    let message = app.storage.edit_message(id, &content_of(body)?).await?;
    app.hub.broadcast(&ServerEvent::MessageUpdated { message: message.clone() });
    Ok(Json(message))
}

async fn delete_message(State(app): State<Shared>, auth: Auth, Path(id): Path<MessageId>) -> Result<StatusCode> {
    let message = app.storage.message(id).await?;
    if message.author_id != auth.user.id && !auth.user.role.can_manage_messages() {
        return Err(Failure::forbidden());
    }
    app.storage.delete_message(id).await?;
    app.hub.broadcast(&ServerEvent::MessageDeleted { channel_id: message.channel_id, message_id: id });
    Ok(StatusCode::NO_CONTENT)
}
