//! Everything that is not UI, on its own tokio runtime. [`Client`](crate::Client) sends it
//! [`Order`]s, and the program passes what comes back through the client; neither side ever
//! waits.

use sleep_plugin::{
    events::Events,
    sound::{PlaySink, Work},
};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Method, StatusCode};
use serde::{Serialize, de::DeserializeOwned};
use sleep_media_audio::{AudioEngine, AudioEvent, Health, Settings};
use sleep_media_core::PeerEvent;
use sleep_plugin::stream::{Feed, Sink};
use sleep_plugin::ui;
use sleep_plugin_host::host;
use sleep_protocol::*;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::AbortHandle;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use tracing::{info, warn};
use url::Url;

use crate::network::{check_transport, media_address, next_pause, parse_server};
use crate::storage::Storage;
use crate::voice::Voice;

pub struct Credentials {
    pub server: String,
    pub username: String,
    pub password: String,
    /// `Some` registers a new account; the invite may be empty.
    pub register: Option<String>,
}

pub struct HistoryRequest {
    pub id: u64,
    pub channel: ChannelId,
    pub before: Option<MessageId>,
}

/// What needs no more than to be passed on. Everything with a rule to it is a method of
/// [`Client`](crate::Client).
pub enum Command {
    SignOut,
    LoadHistory(HistoryRequest),
    DeleteMessage(MessageId),
    CreateChannel(CreateChannel),
    DeleteChannel(ChannelId),
    CreateInvite,
    JoinVoice(ChannelId),
    LeaveVoice,
    SetMuted {
        muted: bool,
        deafened: bool,
    },
}

/// All that the backend does, for the client only.
pub(crate) enum Order {
    Command(Command),
    SignIn(Credentials),
    SendMessage(ChannelId, MessageBody),
    Typing(ChannelId),
    /// What a plugin sends to the room on this track from now on.
    Stream {
        spec: TrackSpec,
        feed: Option<Feed>,
    },
    /// What a plugin gets of the stream that this user has under this name.
    Receive {
        user: UserId,
        name: String,
        sink: Option<Sink>,
    },
    /// All that the server sends us of what is on request.
    Subscribe(Vec<Track>),
    Sound(Box<Settings>),
    /// Keep the audio engine running even outside a room (e.g. while sound settings are open).
    KeepAudio(bool),
    /// A plugin wants to know what the nodes do.
    Watch(Events<Work>),
    /// A plugin plays encoded packets locally through the incoming pipeline.
    Play {
        note: String,
        sink: PlaySink,
    },
    StopPlay(u64),
}

pub enum Update {
    SignedIn,
    SignedOut(Option<String>),
    Online(bool),
    Server(ServerEvent),
    History(HistoryRequest, Option<Vec<Message>>),
    Created(Channel),
    /// The channel we are in or joining.
    Voice(Option<ChannelId>),
    VoiceConnected,
    Muted {
        muted: bool,
        deafened: bool,
    },
    Speaking {
        user: UserId,
        speaking: bool,
    },
    /// What plugins draw has changed.
    PluginsShown,
    /// What the plugin with this folder wants of the window.
    PluginUi(&'static str, ui::Action),
    Invite(String),
    Notice(String),
    /// How the nodes are that run.
    Nodes(BTreeMap<Arc<str>, Health>),
}

/// Something has happened. [`Client::update`](crate::Client::update) makes an [`Update`] of
/// it, or does all there is to do itself.
pub struct Incoming(pub(crate) Event);

pub(crate) enum Event {
    Update(Update),
    /// From the plugin with this folder.
    Plugin(&'static str, host::Event),
}

impl From<Update> for Incoming {
    fn from(update: Update) -> Self {
        Self(Event::Update(update))
    }
}

impl Incoming {
    /// The channel whose messages it changes.
    pub fn messages_of(&self) -> Option<ChannelId> {
        match &self.0 {
            Event::Update(update) => update.messages_of(),
            Event::Plugin(..) => None,
        }
    }
}

impl Update {
    pub(crate) fn messages_of(&self) -> Option<ChannelId> {
        match self {
            Self::History(HistoryRequest { channel, .. }, _) => Some(*channel),
            Self::Server(
                ServerEvent::MessageCreated { message: Message { channel_id, .. } }
                | ServerEvent::MessageUpdated { message: Message { channel_id, .. } }
                | ServerEvent::MessageDeleted { channel_id, .. }
                | ServerEvent::ChannelDeleted { channel_id },
            ) => Some(*channel_id),
            _ => None,
        }
    }
}

pub(crate) struct Backend {
    orders: UnboundedSender<Order>,
    updates: UnboundedSender<Incoming>,
}

impl Backend {
    /// Signs in to this server if the storage has a token for it.
    pub fn start(
        server: String,
        sound: Settings,
        storage: Arc<dyn Storage>,
    ) -> Result<(Self, UnboundedReceiver<Incoming>)> {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
        let (orders, inbox) = unbounded_channel();
        let (updates, update_rx) = unbounded_channel();
        let shared = updates.clone();
        std::thread::Builder::new().name("backend".into()).spawn(move || {
            runtime.block_on(Actor::new(sound, storage, shared).run(server, inbox));
        })?;
        Ok((Self { orders, updates }, update_rx))
    }

    pub fn send(&self, order: Order) {
        let _ = self.orders.send(order);
    }

    /// For the program, in line with everything else.
    pub fn update(&self, update: Update) {
        let _ = self.updates.send(update.into());
    }

    pub fn notice(&self, text: String) {
        self.update(Update::Notice(text));
    }

    /// Passes on what the plugin draws, or wants.
    pub fn on_plugin(&self, plugin: &'static str) -> impl FnMut(host::Event) + Send + 'static {
        let updates = self.updates.clone();
        move |event| drop(updates.send(Incoming(Event::Plugin(plugin, event))))
    }
}

// ---- HTTP ----

#[derive(Clone)]
struct Api {
    http: reqwest::Client,
    /// As the user has typed it. The token is stored under it.
    server: String,
    base: Url,
    token: String,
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
    SignedIn(Api),
    Reply(Update),
    Event(ServerEvent),
    Socket(Option<UnboundedSender<ClientCommand>>),
    Expired,
    Resolved {
        generation: u64,
        result: Result<SocketAddr>,
    },
    Peer {
        generation: u64,
        event: PeerEvent,
    },
    Audio(AudioEvent),
    /// The pause after a lost connection is over.
    Rejoin(u64),
}

struct Login {
    api: Api,
    socket: Option<UnboundedSender<ClientCommand>>,
    task: AbortHandle,
    me: Option<UserId>,
}

struct Actor {
    sound: Settings,
    storage: Arc<dyn Storage>,
    muted: bool,
    deafened: bool,
    keep_audio: bool,
    watchers: Vec<Events<Work>>,
    local_players: HashMap<u64, PlaySink>,
    /// Runs on demand: in a room, while sound settings are open, or while a plugin uses it.
    audio: Option<Arc<AudioEngine>>,
    updates: UnboundedSender<Incoming>,
    internal: UnboundedSender<Internal>,
    inbox: UnboundedReceiver<Internal>,
    http: reqwest::Client,
    login: Option<Login>,
    voice: Option<Voice>,
    /// The channel the user wants to be in; survives reconnects.
    wanted: Option<ChannelId>,
    generation: u64,
    /// When the media connection came up; `None` until then.
    connected: Option<Instant>,
    rejoin_pause: Duration,
}

impl Actor {
    fn new(sound: Settings, storage: Arc<dyn Storage>, updates: UnboundedSender<Incoming>) -> Self {
        let (internal, inbox) = unbounded_channel();
        let http = reqwest::Client::builder().timeout(Duration::from_secs(15)).build().unwrap_or_default();
        Self {
            sound,
            storage,
            muted: false,
            deafened: false,
            keep_audio: false,
            watchers: vec![],
            local_players: HashMap::new(),
            audio: None,
            updates,
            internal,
            inbox,
            http,
            login: None,
            voice: None,
            wanted: None,
            generation: 0,
            connected: None,
            rejoin_pause: Duration::ZERO,
        }
    }

    async fn run(mut self, server: String, mut orders: UnboundedReceiver<Order>) {
        match (parse_server(&server), self.storage.token(&server)) {
            (Ok(base), Some(token)) => self.signed_in(Api { http: self.http.clone(), server, base, token }),
            _ => self.update(Update::SignedOut(None)),
        }
        loop {
            tokio::select! {
                order = orders.recv() => match order {
                    Some(order) => self.order(order),
                    None => return,
                },
                Some(event) = self.inbox.recv() => self.internal(event),
            }
        }
    }

    fn update(&self, update: Update) {
        let _ = self.updates.send(update.into());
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
        done: impl FnOnce(Option<T>) -> Option<Update> + Send + 'static,
    ) where
        F: Future<Output = Result<T, CallError>> + Send + 'static,
    {
        let Some(login) = &self.login else { return };
        let future = call(login.api.clone());
        let internal = self.internal.clone();
        tokio::spawn(async move {
            let value = match future.await {
                Ok(v) => Some(v),
                Err(CallError::Unauthorized) => return drop(internal.send(Internal::Expired)),
                Err(CallError::Other(e)) => {
                    let _ = internal.send(Internal::Reply(Update::Notice(e.to_string())));
                    None
                }
            };
            if let Some(update) = done(value) {
                let _ = internal.send(Internal::Reply(update));
            }
        });
    }

    fn order(&mut self, order: Order) {
        match order {
            Order::Command(command) => self.command(command),
            Order::SignIn(c) => self.sign_in(c),
            // The results of these come back as server events.
            Order::SendMessage(channel, body) => {
                self.post(Method::POST, format!("/channels/{channel}/messages"), Some(body));
            }
            Order::Typing(channel_id) => self.to_server(ClientCommand::Typing { channel_id }),
            Order::Stream { spec, feed } => self.stream(spec, feed),
            Order::Receive { user, name, sink } => {
                if let Some(voice) = &mut self.voice {
                    voice.receive(user, name, sink);
                }
            }
            Order::Subscribe(tracks) => self.to_server(ClientCommand::VoiceSubscribe { tracks }),
            Order::KeepAudio(keep) => {
                self.keep_audio = keep;
                self.apply_audio();
            }
            Order::Watch(watcher) => {
                self.watchers.retain(Events::is_heard);
                self.watchers.push(watcher);
                self.apply_audio();
            }
            Order::Play { note, sink } => {
                let id = sink.id();
                self.local_players.insert(id, sink);
                self.apply_audio();
                if let (Some(audio), Some(sink)) = (&self.audio, self.local_players.get(&id)) {
                    let player = audio.player(0, note);
                    sink.attach(move |p| player.play(p.time, p.data));
                }
            }
            Order::StopPlay(id) => {
                if self.local_players.remove(&id).is_some() {
                    self.apply_audio();
                }
            }
            Order::Sound(sound) => {
                self.sound = *sound;
                self.apply_audio();
            }
        }
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::SignOut => {
                self.forget_token();
                self.post(Method::POST, "/auth/logout".into(), None::<()>);
                self.sign_out(None);
            }
            Command::LoadHistory(request) => {
                let HistoryRequest { channel, before, .. } = request;
                let query = before.map(|b| format!("?before={b}")).unwrap_or_default();
                let path = format!("/channels/{channel}/messages{query}");
                self.api(
                    move |api| async move { api.json(Method::GET, &path, NO_BODY).await },
                    move |page| Some(Update::History(request, page)),
                );
            }
            // The results of most come back as server events.
            Command::DeleteMessage(id) => self.post(Method::DELETE, format!("/messages/{id}"), None::<()>),
            Command::CreateChannel(body) => self.api(
                move |api| async move { api.json(Method::POST, "/channels", Some(&body)).await },
                |channel| channel.map(Update::Created),
            ),
            Command::DeleteChannel(id) => self.post(Method::DELETE, format!("/channels/{id}"), None::<()>),
            Command::CreateInvite => self.api(
                |api| async move { api.json::<Invite>(Method::POST, "/invites", NO_BODY).await },
                |invite| invite.map(|i| Update::Invite(i.code)),
            ),
            Command::JoinVoice(channel) => {
                self.rejoin_pause = Duration::ZERO;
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
                self.update(Update::Muted { muted, deafened });
                self.apply_audio();
                self.announce();
            }
        }
    }

    fn post<B: Serialize + Send + Sync + 'static>(&self, method: Method, path: String, body: Option<B>) {
        self.api(move |api| async move { api.call(method, &path, body.as_ref()).await.map(drop) }, |_| None);
    }

    // ---- session ----

    fn forget_token(&self) {
        if let Some(login) = &self.login {
            self.storage.forget_token(&login.api.server);
        }
    }

    fn sign_in(&mut self, c: Credentials) {
        let base = match parse_server(&c.server).and_then(|u| check_transport(&u).map(|()| u)) {
            Ok(u) => u,
            Err(e) => return self.update(Update::SignedOut(Some(e.to_string()))),
        };
        let mut api = Api { http: self.http.clone(), server: c.server, base, token: String::new() };
        let internal = self.internal.clone();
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
                    api.token = auth.token;
                    Internal::SignedIn(api)
                }
                Err(CallError::Unauthorized) => {
                    Internal::Reply(Update::SignedOut(Some("Неверный логин или пароль".into())))
                }
                Err(CallError::Other(e)) => Internal::Reply(Update::SignedOut(Some(e.to_string()))),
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
        // Discard all pending HTTP, socket and media replies from the previous login.
        (self.internal, self.inbox) = unbounded_channel();
        self.wanted = None;
        self.end_voice();
        if let Some(login) = self.login.take() {
            login.task.abort();
        }
    }

    fn sign_out(&mut self, reason: Option<String>) {
        self.sign_out_quietly();
        self.update(Update::SignedOut(reason));
    }

    fn internal(&mut self, event: Internal) {
        match event {
            Internal::SignedIn(api) => {
                // Only now: the user may have signed out while the server was answering.
                self.storage.save_token(&api.server, &api.token);
                self.signed_in(api);
            }
            Internal::Reply(update) => self.update(update),
            Internal::Expired => {
                if self.login.is_some() {
                    self.forget_token();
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
            Internal::Audio(event) => self.audio_event(event),
            Internal::Resolved { generation, result } if generation == self.generation => self.start_voice(result),
            Internal::Peer { generation, event } if generation == self.generation => self.peer_event(event),
            Internal::Rejoin(generation) if generation == self.generation => self.join(),
            Internal::Peer { .. } | Internal::Resolved { .. } | Internal::Rejoin(_) => {}
        }
    }

    fn server_event(&mut self, event: ServerEvent) {
        let session = self.voice.as_ref().and_then(|v| v.session);
        match event {
            ServerEvent::VoiceJoined { session, channel_id, answer, turn } => {
                if let Some(v) = self.voice.as_mut().filter(|v| v.channel == channel_id && v.session.is_none()) {
                    v.answered(session, answer, turn);
                    self.publish();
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
            ServerEvent::TrackPaused { track, paused } => {
                if let Some(v) = &self.voice {
                    v.paused(&track, paused);
                }
            }
            ServerEvent::VoiceOffer { .. } | ServerEvent::VoiceClosed { .. } => {}
            ServerEvent::Error { message } => self.notice(message),
            event => {
                if let ServerEvent::Ready { me, protocol, .. } = &event {
                    if *protocol != PROTOCOL_VERSION {
                        return self.sign_out(Some("Версии клиента и сервера несовместимы".into()));
                    }
                    if let Some(login) = &mut self.login {
                        login.me = Some(*me);
                    }
                    self.update(Update::Server(event));
                    self.join();
                } else {
                    self.update(Update::Server(event));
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
        let generation = self.generation;
        let (base, internal) = (login.api.base.clone(), self.internal.clone());
        tokio::spawn(async move {
            let host = base.host_str().unwrap_or_default().trim_matches(['[', ']']).to_owned();
            let port = base.port_or_known_default().unwrap_or(443);
            let result = match tokio::net::lookup_host((host, port)).await {
                Ok(found) => media_address(found.collect()).context("адрес сервера не найден"),
                Err(e) => Err(e.into()),
            };
            let _ = internal.send(Internal::Resolved { generation, result });
        });
    }

    fn start_voice(&mut self, server: Result<SocketAddr>) {
        let Some(channel) = self.wanted else { return };
        let Some(me) = self.login.as_ref().and_then(|l| l.me) else { return };
        let generation = self.generation;
        let internal = self.internal.clone();
        let graph = &self.sound.graph;
        let started = server.and_then(|server| {
            Voice::start(server, channel, graph, me, move |event| {
                drop(internal.send(Internal::Peer { generation, event }))
            })
        });
        match started {
            Ok((voice, offer, tracks)) => {
                self.voice = Some(voice);
                self.apply_audio();
                if let Some(voice) = &mut self.voice {
                    voice.audio.clone_from(&self.audio);
                }
                self.to_server(ClientCommand::VoiceJoin { channel_id: channel, offer, tracks });
            }
            Err(e) => {
                self.wanted = None;
                self.update(Update::Voice(None));
                self.notice(format!("Не удалось войти в канал: {e:#}"));
            }
        }
    }

    fn end_voice(&mut self) {
        // Invalidate address lookups, peer events and retries, even for the same room.
        self.generation += 1;
        self.connected = None;
        self.voice = None;
        self.update(Update::Voice(None));
        self.apply_audio();
    }

    fn peer_event(&mut self, event: PeerEvent) {
        let Some(voice) = &mut self.voice else { return };
        match event {
            PeerEvent::Connected => {
                self.connected = Some(Instant::now());
                self.update(Update::VoiceConnected);
            }
            PeerEvent::Answer(answer) => {
                if let Some(session) = voice.session {
                    self.to_server(ClientCommand::VoiceAnswer { session, answer });
                }
            }
            PeerEvent::Media { mid, video: false, frame, .. } => voice.sound(mid, frame),
            PeerEvent::Media { mid, frame, contiguous, keyframe, .. } => {
                voice.picture(mid, frame, contiguous, keyframe)
            }
            PeerEvent::KeyframeRequested(mid) => voice.keyframe_requested(mid),
            PeerEvent::Bandwidth(bps) => voice.bandwidth(bps),
            PeerEvent::ViewerLimit(mid, bps) => voice.viewer_limit(mid, bps),
            PeerEvent::Closed(reason) => {
                // A network change (Wi-Fi switch, sleep) lands here: rejoin.
                warn!("media connection closed: {reason}");
                let Some(channel) = self.wanted else { return };
                let lasted = self.connected.map(|at| at.elapsed());
                if lasted.is_none() && self.rejoin_pause.is_zero() {
                    self.notice("Нет связи с голосовым сервером, пробую ещё раз");
                }
                let pause = next_pause(self.rejoin_pause, lasted);
                self.rejoin_pause = pause;
                // Closes the devices for the time of the pause.
                self.end_voice();
                self.update(Update::Voice(Some(channel)));
                let generation = self.generation;
                let internal = self.internal.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(pause).await;
                    let _ = internal.send(Internal::Rejoin(generation));
                });
            }
        }
    }

    fn audio_settings(&self) -> Settings {
        Settings {
            muted: self.muted || self.deafened,
            deafened: self.deafened,
            watchers: self.watchers.clone(),
            ..self.sound.clone()
        }
    }

    fn apply_audio(&mut self) {
        self.watchers.retain(Events::is_heard);
        if self.voice.is_none() && !self.keep_audio && self.watchers.is_empty() && self.local_players.is_empty() {
            self.audio = None;
            return self.update(Update::Nodes(BTreeMap::new()));
        }
        let settings = self.audio_settings();
        if self.voice.as_mut().is_some_and(|v| v.set_exits(&settings.graph)) {
            self.publish();
        }
        if let Some(audio) = &self.audio {
            return audio.apply(settings);
        }
        let internal = self.internal.clone();
        match AudioEngine::start(settings, move |e| drop(internal.send(Internal::Audio(e)))) {
            Ok(engine) => self.audio = Some(engine.into()),
            Err(e) => self.notice(format!("Звук: {e}")),
        }
    }

    fn audio_event(&self, event: AudioEvent) {
        match event {
            AudioEvent::Packet { exit, time, data } => {
                if let Some(voice) = &self.voice {
                    voice.send(&exit, time, data);
                }
            }
            AudioEvent::Speaking { source, speaking } => {
                if self.voice.is_some()
                    && source != Some(0)
                    && let Some(user) = source.map(UserId).or_else(|| self.login.as_ref()?.me)
                {
                    self.update(Update::Speaking { user, speaking });
                }
            }
            AudioEvent::NodeError(e) => self.notice(format!("Отключилось: {e}")),
            AudioEvent::Nodes(nodes) => self.update(Update::Nodes(nodes)),
        }
    }

    fn publish(&self) {
        if let Some(voice) = &self.voice {
            self.to_server(ClientCommand::VoicePublish { tracks: voice.published() });
        }
    }

    fn announce(&self) {
        if self.voice.is_some() {
            self.to_server(ClientCommand::VoiceUpdate {
                muted: self.muted || self.deafened,
                deafened: self.deafened,
            });
        }
    }

    fn stream(&mut self, spec: TrackSpec, feed: Option<Feed>) {
        let Some(voice) = &mut self.voice else { return };
        match feed {
            Some(feed) => voice.stream(spec, feed),
            None => voice.stop_streaming(&spec.name),
        }
        self.publish();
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
    internal.send(Internal::Socket(Some(tx))).map_err(|_| anyhow!("signed out"))?;
    loop {
        tokio::select! {
            command = outbox.recv() => {
                let Some(command) = command else { return Ok(()) };
                sink.send(tungstenite::Message::text(serde_json::to_string(&command)?)).await?;
            }
            // The server pings every 20 s: silence means a dead connection.
            message = tokio::time::timeout(Duration::from_secs(50), source.next()) => match message? {
                Some(Ok(tungstenite::Message::Text(text))) => match serde_json::from_str(&text) {
                    Ok(event) => internal.send(Internal::Event(event)).map_err(|_| anyhow!("signed out"))?,
                    Err(e) => warn!("unknown server event: {e}"),
                },
                None | Some(Ok(tungstenite::Message::Close(_))) => return Ok(()),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
            }
        }
    }
}
