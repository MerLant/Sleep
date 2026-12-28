//! Everything that is not UI, on its own tokio runtime. The UI sends
//! [`Command`]s and receives [`Update`]s; neither side ever waits.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Method, StatusCode};
use serde::{Serialize, de::DeserializeOwned};
use sleep_media_capture::{Source, Target};
use sleep_media_core::PeerEvent;
use sleep_protocol::*;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use tracing::{info, warn};
use url::Url;

use crate::settings::{self, Settings};
use crate::voice::{Screen, Voice};

pub struct Credentials {
    pub server: String,
    pub username: String,
    pub password: String,
    /// `Some` registers a new account; the invite may be empty.
    pub register: Option<String>,
}

pub enum Command {
    /// Use the token from the keychain, if there is one.
    Resume {
        server: String,
    },
    SignIn(Credentials),
    SignOut,
    LoadHistory {
        channel: ChannelId,
        before: Option<MessageId>,
    },
    SendMessage {
        channel: ChannelId,
        content: String,
    },
    Typing(ChannelId),
    DeleteMessage(MessageId),
    CreateChannel {
        name: String,
        kind: ChannelKind,
    },
    DeleteChannel(ChannelId),
    CreateInvite,
    JoinVoice(ChannelId),
    LeaveVoice,
    SetMuted {
        muted: bool,
        deafened: bool,
    },
    ListSources,
    ListDevices,
    Share(Option<Target>),
    Watch(Option<UserId>),
    Configure(Settings),
}

pub enum Update {
    SignedIn,
    SignedOut {
        reason: Option<String>,
    },
    Online(bool),
    Server(ServerEvent),
    History {
        channel: ChannelId,
        page: Vec<Message>,
    },
    HistoryFailed(ChannelId),
    /// The channel we are in or joining.
    Voice(Option<ChannelId>),
    VoiceConnected,
    Speaking {
        user: UserId,
        speaking: bool,
    },
    Sources(Vec<Source>),
    Devices {
        inputs: Vec<String>,
        outputs: Vec<String>,
    },
    Sharing(bool),
    ShareEnded(String),
    /// A new picture is waiting in the [`Screen`].
    Picture,
    Invite(String),
    Notice(String),
}

#[derive(Clone)]
pub struct Backend {
    commands: UnboundedSender<Command>,
    pub screen: Screen,
}

impl Backend {
    pub fn start(settings: Settings) -> Result<(Self, UnboundedReceiver<Update>)> {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let (commands, inbox) = unbounded_channel();
        let (updates, update_rx) = unbounded_channel();
        let screen = Screen::default();
        let shared = screen.clone();
        std::thread::Builder::new().name("backend".into()).spawn(move || {
            runtime.block_on(Actor::new(settings, updates, shared).run(inbox));
        })?;
        Ok((Self { commands, screen }, update_rx))
    }

    pub fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }
}

// ---- HTTP ----

#[derive(Clone)]
struct Api {
    http: reqwest::Client,
    base: Url,
    token: String,
}

/// Accepts "host", "host:port" or a full URL. A bare host means HTTPS.
fn parse_server(input: &str) -> Result<Url> {
    let input = input.trim().trim_end_matches('/');
    let full = if input.contains("://") { input.to_owned() } else { format!("https://{input}") };
    let url = Url::parse(&full).context("Неверный адрес сервера")?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        bail!("Неверный адрес сервера");
    }
    Ok(url)
}

/// Plain HTTP exposes the password, so it is allowed for this machine only,
/// unless the user typed `http://` for a private network address.
fn check_transport(url: &Url) -> Result<()> {
    let private = match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost" || d.ends_with(".local"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local(),
        None => false,
    };
    if url.scheme() == "http" && !private {
        bail!("Для сервера в интернете нужен https://");
    }
    Ok(())
}

impl Api {
    fn url(&self, path: &str) -> Result<Url> {
        Ok(self.base.join(&format!("/api/v1{path}"))?)
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<reqwest::Response, CallError> {
        let mut request = self.http.request(method, self.url(path).map_err(CallError::Other)?);
        if !self.token.is_empty() {
            request = request.bearer_auth(&self.token);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|e| {
            warn!("request failed: {e}");
            CallError::Other(anyhow!("Сервер недоступен"))
        })?;
        if response.status() == StatusCode::UNAUTHORIZED && !self.token.is_empty() {
            return Err(CallError::Unauthorized);
        }
        if !response.status().is_success() {
            let status = response.status();
            let text = response.json::<ApiError>().await.map_or_else(|_| status.to_string(), |e| e.error);
            return Err(CallError::Other(anyhow!(text)));
        }
        Ok(response)
    }

    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T, CallError> {
        let response = self.call(method, path, body).await?;
        response.json().await.map_err(|e| CallError::Other(e.into()))
    }
}

const NO_BODY: Option<&()> = None;

enum CallError {
    /// The session was revoked or has expired.
    Unauthorized,
    Other(anyhow::Error),
}

// ---- actor ----

/// Results of background work, tagged so that stale ones can be ignored.
enum Internal {
    SignedIn { api: Api },
    SignInFailed(String),
    Event(ServerEvent),
    Socket(Option<UnboundedSender<ClientCommand>>),
    Expired,
    Resolved { channel: ChannelId, result: Result<SocketAddr> },
    Peer { generation: u64, event: PeerEvent },
}

struct Login {
    api: Api,
    socket: Option<UnboundedSender<ClientCommand>>,
    task: AbortHandle,
    me: Option<UserId>,
}

struct Actor {
    settings: Settings,
    muted: bool,
    deafened: bool,
    updates: UnboundedSender<Update>,
    internal: UnboundedSender<Internal>,
    inbox: Option<UnboundedReceiver<Internal>>,
    http: reqwest::Client,
    login: Option<Login>,
    voice: Option<Voice>,
    /// The channel the user wants to be in; survives reconnects.
    wanted: Option<ChannelId>,
    generation: u64,
    screen: Screen,
}

impl Actor {
    fn new(settings: Settings, updates: UnboundedSender<Update>, screen: Screen) -> Self {
        let (internal, inbox) = unbounded_channel();
        let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().unwrap_or_default();
        Self {
            settings,
            muted: false,
            deafened: false,
            updates,
            internal,
            inbox: Some(inbox),
            http,
            login: None,
            voice: None,
            wanted: None,
            generation: 0,
            screen,
        }
    }

    async fn run(mut self, mut commands: UnboundedReceiver<Command>) {
        let Some(mut inbox) = self.inbox.take() else { return };
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(c) => self.command(c),
                    None => return,
                },
                Some(event) = inbox.recv() => self.internal(event),
            }
        }
    }

    fn update(&self, update: Update) {
        let _ = self.updates.send(update);
    }

    fn notice(&self, text: impl std::fmt::Display) {
        self.update(Update::Notice(text.to_string()));
    }

    fn to_server(&self, command: ClientCommand) {
        if let Some(socket) = self.login.as_ref().and_then(|l| l.socket.as_ref()) {
            let _ = socket.send(command);
        }
    }

    /// Runs an API call in the background and reports failures.
    fn api<T: Send + 'static, F>(
        &self,
        call: impl FnOnce(Api) -> F,
        done: impl FnOnce(Result<T>, &UnboundedSender<Update>) + Send + 'static,
    ) where
        F: Future<Output = Result<T, CallError>> + Send + 'static,
    {
        let Some(login) = &self.login else { return };
        let future = call(login.api.clone());
        let (updates, internal) = (self.updates.clone(), self.internal.clone());
        tokio::spawn(async move {
            match future.await {
                Ok(v) => done(Ok(v), &updates),
                Err(CallError::Unauthorized) => {
                    let _ = internal.send(Internal::Expired);
                }
                Err(CallError::Other(e)) => {
                    let _ = updates.send(Update::Notice(e.to_string()));
                    done(Err(e), &updates);
                }
            }
        });
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Resume { server } => match (parse_server(&server), settings::load_token(&server)) {
                (Ok(base), Some(token)) => self.signed_in(Api { http: self.http.clone(), base, token }),
                _ => self.update(Update::SignedOut { reason: None }),
            },
            Command::SignIn(c) => self.sign_in(c),
            Command::SignOut => {
                settings::forget_token(&self.settings.server);
                self.api(
                    |api| async move { api.call(Method::POST, "/auth/logout", NO_BODY).await.map(drop) },
                    |_, _| {},
                );
                self.sign_out(None);
            }
            Command::LoadHistory { channel, before } => {
                let before = before.map(|b| format!("?before={b}")).unwrap_or_default();
                let path = format!("/channels/{channel}/messages{before}");
                self.api(
                    move |api| async move { api.json::<Vec<Message>>(Method::GET, &path, NO_BODY).await },
                    move |page, updates| {
                        let _ = updates.send(match page {
                            Ok(page) => Update::History { channel, page },
                            Err(_) => Update::HistoryFailed(channel),
                        });
                    },
                );
            }
            // The results of these come back as server events.
            Command::SendMessage { channel, content } => {
                self.post(Method::POST, format!("/channels/{channel}/messages"), Some(MessageBody { content }));
            }
            Command::Typing(channel_id) => self.to_server(ClientCommand::Typing { channel_id }),
            Command::DeleteMessage(id) => self.post(Method::DELETE, format!("/messages/{id}"), None::<()>),
            Command::CreateChannel { name, kind } => {
                self.post(Method::POST, "/channels".into(), Some(CreateChannel { name, kind }));
            }
            Command::DeleteChannel(id) => self.post(Method::DELETE, format!("/channels/{id}"), None::<()>),
            Command::CreateInvite => self.api(
                |api| async move { api.json::<Invite>(Method::POST, "/invites", NO_BODY).await },
                |invite, updates| {
                    if let Ok(i) = invite {
                        let _ = updates.send(Update::Invite(i.code));
                    }
                },
            ),
            Command::JoinVoice(channel) => {
                self.wanted = Some(channel);
                self.join();
            }
            Command::LeaveVoice => {
                self.wanted = None;
                self.to_server(ClientCommand::VoiceLeave);
                self.end_voice();
            }
            Command::SetMuted { muted, deafened } => {
                (self.muted, self.deafened) = (muted, deafened);
                self.apply_audio();
                self.announce();
            }
            Command::ListSources => {
                let updates = self.updates.clone();
                // Slow on macOS, and may show the permission prompt.
                tokio::task::spawn_blocking(move || {
                    let _ = updates.send(match sleep_media_capture::sources() {
                        Ok(list) => Update::Sources(list),
                        Err(e) => Update::Notice(format!("Нет доступа к захвату экрана: {e}")),
                    });
                });
            }
            Command::ListDevices => {
                let updates = self.updates.clone();
                tokio::task::spawn_blocking(move || {
                    let (inputs, outputs) = (sleep_media_audio::input_devices(), sleep_media_audio::output_devices());
                    let _ = updates.send(Update::Devices { inputs, outputs });
                });
            }
            Command::Share(target) => self.share(target.as_ref()),
            Command::Watch(user) => {
                if let Some(v) = &mut self.voice {
                    v.watch(user);
                }
                self.to_server(ClientCommand::VoiceWatch { user_id: user });
            }
            Command::Configure(settings) => {
                self.settings = settings;
                self.apply_audio();
            }
        }
    }

    fn post<B: Serialize + Send + Sync + 'static>(&self, method: Method, path: String, body: Option<B>) {
        self.api(move |api| async move { api.call(method, &path, body.as_ref()).await.map(drop) }, |_, _| {});
    }

    // ---- session ----

    fn sign_in(&mut self, c: Credentials) {
        let base = match parse_server(&c.server).and_then(|u| check_transport(&u).map(|()| u)) {
            Ok(u) => u,
            Err(e) => return self.update(Update::SignedOut { reason: Some(e.to_string()) }),
        };
        let mut api = Api { http: self.http.clone(), base, token: String::new() };
        let internal = self.internal.clone();
        self.settings.server = c.server.clone();
        tokio::spawn(async move {
            let result = match c.register {
                Some(invite) => {
                    let invite = Some(invite).filter(|i| !i.trim().is_empty());
                    let body =
                        RegisterRequest { username: c.username, password: c.password, display_name: None, invite };
                    api.json::<AuthResponse>(Method::POST, "/auth/register", Some(&body)).await
                }
                None => {
                    let body = LoginRequest { username: c.username, password: c.password };
                    api.json::<AuthResponse>(Method::POST, "/auth/login", Some(&body)).await
                }
            };
            let _ = internal.send(match result {
                Ok(auth) => {
                    settings::save_token(&c.server, &auth.token);
                    api.token = auth.token;
                    Internal::SignedIn { api }
                }
                Err(CallError::Unauthorized) => Internal::SignInFailed("Неверный логин или пароль".into()),
                Err(CallError::Other(e)) => Internal::SignInFailed(e.to_string()),
            });
        });
    }

    fn signed_in(&mut self, api: Api) {
        self.sign_out_quietly();
        let task = tokio::spawn(socket_loop(api.clone(), self.internal.clone())).abort_handle();
        self.login = Some(Login { api, socket: None, task, me: None });
        self.update(Update::SignedIn);
    }

    fn sign_out_quietly(&mut self) {
        self.wanted = None;
        self.end_voice();
        if let Some(login) = self.login.take() {
            login.task.abort();
        }
    }

    fn sign_out(&mut self, reason: Option<String>) {
        self.sign_out_quietly();
        self.update(Update::SignedOut { reason });
    }

    fn internal(&mut self, event: Internal) {
        match event {
            Internal::SignedIn { api } => self.signed_in(api),
            Internal::SignInFailed(reason) => self.update(Update::SignedOut { reason: Some(reason) }),
            Internal::Expired => {
                if self.login.is_some() {
                    settings::forget_token(&self.settings.server);
                    self.sign_out(Some("Сессия истекла, войдите снова".into()));
                }
            }
            Internal::Socket(socket) => {
                let online = socket.is_some();
                if let Some(login) = &mut self.login {
                    login.socket = socket;
                    self.update(Update::Online(online));
                }
                if !online {
                    // The server ends voice with the socket; `Ready` rejoins.
                    self.end_voice();
                }
            }
            Internal::Event(event) => self.server_event(event),
            Internal::Resolved { channel, result } => self.start_voice(channel, result),
            Internal::Peer { generation, event } if generation == self.generation => self.peer_event(event),
            Internal::Peer { .. } => {}
        }
    }

    fn server_event(&mut self, event: ServerEvent) {
        let session = self.voice.as_ref().and_then(|v| v.session);
        match event {
            ServerEvent::VoiceJoined { session, channel_id, answer } => {
                if let Some(v) = self.voice.as_mut().filter(|v| v.channel == channel_id && v.session.is_none()) {
                    v.answered(session, answer);
                    self.announce();
                }
            }
            ServerEvent::VoiceOffer { session: s, offer, tracks } if session == Some(s) => {
                if let Some(v) = &mut self.voice {
                    v.offered(offer, tracks);
                }
            }
            ServerEvent::VoiceClosed { session: s, reason } if session == Some(s) => {
                info!("voice closed by the server: {reason}");
                self.wanted = None;
                self.end_voice();
                self.notice(format!("Голосовой канал закрыт: {reason}"));
            }
            ServerEvent::VoiceOffer { .. } | ServerEvent::VoiceClosed { .. } => {}
            ServerEvent::Error { message } => self.notice(message),
            event => {
                let ready = matches!(event, ServerEvent::Ready { .. });
                if let ServerEvent::Ready { me, protocol, .. } = &event {
                    if *protocol != PROTOCOL_VERSION {
                        return self.sign_out(Some("Версии клиента и сервера несовместимы".into()));
                    }
                    if let Some(login) = &mut self.login {
                        login.me = Some(*me);
                    }
                }
                self.update(Update::Server(event));
                if ready && self.wanted.is_some() {
                    self.join();
                }
            }
        }
    }

    // ---- voice ----

    fn join(&mut self) {
        let Some(channel) = self.wanted else { return };
        self.end_voice();
        let Some(login) = &self.login else { return };
        self.update(Update::Voice(Some(channel)));
        let (base, internal) = (login.api.base.clone(), self.internal.clone());
        tokio::spawn(async move {
            let host = base.host_str().unwrap_or_default().trim_matches(['[', ']']).to_owned();
            let port = base.port_or_known_default().unwrap_or(443);
            let result = match tokio::net::lookup_host((host, port)).await {
                Ok(mut found) => found.next().context("адрес сервера не найден"),
                Err(e) => Err(e.into()),
            };
            let _ = internal.send(Internal::Resolved { channel, result });
        });
    }

    fn start_voice(&mut self, channel: ChannelId, server: Result<SocketAddr>) {
        if self.wanted != Some(channel) || self.voice.is_some() {
            return;
        }
        let Some(me) = self.login.as_ref().and_then(|l| l.me) else { return };
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        let internal = self.internal.clone();
        let started = server.and_then(|server| {
            Voice::start(
                server,
                channel,
                self.audio_settings(),
                self.screen.clone(),
                self.updates.clone(),
                me,
                move |event| drop(internal.send(Internal::Peer { generation, event })),
            )
        });
        match started {
            Ok((voice, offer)) => {
                self.generation = generation;
                self.voice = Some(voice);
                self.to_server(ClientCommand::VoiceJoin { channel_id: channel, offer });
            }
            Err(e) => {
                self.wanted = None;
                self.update(Update::Voice(None));
                self.notice(format!("Не удалось войти в канал: {e:#}"));
            }
        }
    }

    fn end_voice(&mut self) {
        self.generation = 0;
        if self.voice.take().is_some() {
            self.update(Update::Sharing(false));
        }
        self.update(Update::Voice(None));
    }

    fn peer_event(&mut self, event: PeerEvent) {
        let Some(voice) = &mut self.voice else { return };
        match event {
            PeerEvent::Connected => self.update(Update::VoiceConnected),
            PeerEvent::Answer(answer) => {
                if let Some(session) = voice.session {
                    self.to_server(ClientCommand::VoiceAnswer { session, answer });
                }
            }
            PeerEvent::Media { mid, frame, contiguous, keyframe, .. } => voice.media(&mid, frame, contiguous, keyframe),
            PeerEvent::KeyframeRequested => voice.keyframe_requested(),
            PeerEvent::Bandwidth(bps) => voice.bandwidth(bps),
            PeerEvent::Closed(reason) => {
                // A network change (Wi-Fi switch, sleep) lands here: rejoin.
                warn!("media connection closed: {reason}");
                self.join();
            }
        }
    }

    fn audio_settings(&self) -> sleep_media_audio::Settings {
        sleep_media_audio::Settings {
            input: self.settings.input_device.clone(),
            output: self.settings.output_device.clone(),
            noise_suppression: self.settings.noise_suppression,
            muted: self.muted || self.deafened,
            deafened: self.deafened,
        }
    }

    fn apply_audio(&self) {
        if let Some(v) = &self.voice {
            v.configure_audio(self.audio_settings());
        }
    }

    fn announce(&self) {
        if let Some(v) = &self.voice {
            self.to_server(ClientCommand::VoiceUpdate {
                muted: self.muted || self.deafened,
                deafened: self.deafened,
                sharing: v.sharing(),
            });
        }
    }

    fn share(&mut self, target: Option<&Target>) {
        let Some(voice) = &mut self.voice else { return };
        let result = match target {
            Some(t) => voice.share(t, self.settings.stream_quality.limits(), self.settings.stream_fps),
            None => {
                voice.stop_share();
                Ok(())
            }
        };
        let sharing = voice.sharing();
        if let Err(e) = result {
            self.notice(format!("Демонстрация не запущена: {e:#}"));
        }
        self.update(Update::Sharing(sharing));
        self.announce();
    }
}

/// Keeps the WebSocket open, reconnecting with growing pauses.
async fn socket_loop(api: Api, internal: UnboundedSender<Internal>) {
    let mut pause = Duration::from_secs(1);
    loop {
        let started = tokio::time::Instant::now();
        match socket(&api, &internal).await {
            Ok(()) => {}
            Err(e) => {
                if let Some(tungstenite::Error::Http(r)) = e.downcast_ref()
                    && r.status().as_u16() == 401
                {
                    let _ = internal.send(Internal::Expired);
                    return;
                }
                warn!("socket: {e:#}");
            }
        }
        if internal.send(Internal::Socket(None)).is_err() {
            return;
        }
        if started.elapsed() > Duration::from_secs(30) {
            pause = Duration::from_secs(1);
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(Duration::from_secs(30));
    }
}

async fn socket(api: &Api, internal: &UnboundedSender<Internal>) -> Result<()> {
    let mut url = api.url("/ws")?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme).map_err(|()| anyhow!("bad server URL"))?;
    let mut request = url.as_str().into_client_request()?;
    request.headers_mut().insert("authorization", format!("Bearer {}", api.token).parse()?);
    let (stream, _) =
        tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(request)).await??;
    let (mut sink, mut source) = stream.split();
    let (tx, mut outbox) = unbounded_channel::<ClientCommand>();
    internal.send(Internal::Socket(Some(tx)))?;
    loop {
        tokio::select! {
            command = outbox.recv() => {
                let Some(command) = command else { return Ok(()) };
                sink.send(tungstenite::Message::text(serde_json::to_string(&command)?)).await?;
            }
            // The server pings every 20 s: silence means a dead connection.
            message = tokio::time::timeout(Duration::from_secs(50), source.next()) => match message? {
                Some(Ok(tungstenite::Message::Text(text))) => match serde_json::from_str(&text) {
                    Ok(event) => internal.send(Internal::Event(event))?,
                    Err(e) => warn!("unknown server event: {e}"),
                },
                None | Some(Ok(tungstenite::Message::Close(_))) => return Ok(()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_addresses() {
        assert_eq!(parse_server("chat.example.org").unwrap().as_str(), "https://chat.example.org/");
        assert_eq!(parse_server(" http://10.0.0.2:8080/ ").unwrap().port(), Some(8080));
        assert!(parse_server("ftp://x").is_err());
        assert!(parse_server("").is_err());
        let ok = |s: &str| check_transport(&parse_server(s).unwrap()).is_ok();
        assert!(ok("http://localhost:8080") && ok("http://192.168.1.5") && ok("chat.example.org"));
        assert!(!ok("http://chat.example.org") && !ok("http://8.8.8.8"));
    }
}
