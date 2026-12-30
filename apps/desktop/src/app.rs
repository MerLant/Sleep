//! The window: state, input handling and event processing. Layout is in
//! [`view`].

mod nodes;
mod plugin_ui;
#[cfg(debug_assertions)]
mod script;
mod view;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext, Context, Entity, ListAlignment, ListState, NativeView, PathPromptOptions, Subscription, Task, Window,
    px,
};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::slider::{SliderEvent, SliderState};
use sleep_media_video::{Picture, Request, Sounds, Stream, Viewer, Watcher, sharers};
use sleep_protocol::*;
use tokio::sync::mpsc::UnboundedReceiver;

use self::nodes::NodesPage;
use self::plugin_ui::PluginUi;
use crate::backend::{Backend, Command, Credentials, HistoryRequest, Screen, Update};
use crate::model::Model;
use crate::plugins;
use crate::settings::{Heard, Settings, Volumes};

#[derive(PartialEq)]
enum Stage {
    /// Trying the remembered login.
    Starting,
    SignedOut(Option<String>),
    SigningIn,
    Main,
}

/// What is between the list and the messages. If nothing is, messages take its place.
#[derive(Default, PartialEq)]
enum Center {
    /// The screen we watch, if any.
    #[default]
    Content,
    /// Everybody on the server.
    People,
    Settings,
    /// A page of the plugin with this folder.
    Page(&'static str, String),
}

#[derive(Default, PartialEq, Clone, Copy)]
enum Tab {
    #[default]
    Sound,
    Plugins,
    Account,
}

/// What needs a second click.
#[derive(PartialEq, Clone, Copy)]
enum Ask {
    Allow,
    Remove,
}

/// What a bin deletes. There is no way back, so it asks first.
#[derive(PartialEq, Clone, Copy)]
enum Deleting {
    Channel(ChannelId),
    Message(MessageId),
}

/// Only one action can be waiting for confirmation.
#[derive(PartialEq)]
enum Pending {
    Delete(Deleting),
    Move(ChannelId, Option<UserId>),
    Plugin(String, Ask),
}

struct Fields {
    server: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    invite: Entity<InputState>,
    message: Entity<InputState>,
    channel: Entity<InputState>,
}

struct VoiceUi {
    channel: ChannelId,
    connected: bool,
}

struct Watching {
    user: UserId,
    size: Option<(u32, u32)>,
    paused: bool,
    surface: Surface,
}

enum Surface {
    Native(NativeView),
    Frames(Screen, Option<Arc<gpui::RenderImage>>),
}

/// Discarded as a unit when leaving the server.
#[derive(Default)]
struct Session {
    online: bool,
    selected: Option<ChannelId>,
    /// `Some` while the field for the name of a new room or topic is open.
    creating: Option<ChannelKind>,
    pending: Option<Pending>,
    /// Whose screen to open as soon as the room is connected.
    to_watch: Option<UserId>,
    invite: Option<String>,
    typing: HashMap<UserId, (ChannelId, Instant)>,
    typing_sent: Option<Instant>,
    voice: Option<VoiceUi>,
    /// Whose menu is open.
    tuned: Option<UserId>,
    drafts: HashMap<ChannelId, String>,
    /// The screen we watch takes the place of messages, too. Kept for the next one.
    chat_hidden: bool,
    /// The sliders of volumes, made when they are first shown.
    faders: HashMap<(UserId, Heard), (Entity<SliderState>, Subscription)>,
    /// What we show, and with which plugin.
    shown: Option<(&'static str, Request)>,
    watching: Option<Watching>,
}

impl Session {
    fn confirmed(&mut self, action: Pending) -> bool {
        let confirmed = self.pending.as_ref() == Some(&action);
        self.pending = (!confirmed).then_some(action);
        confirmed
    }

    fn moving(&self) -> Option<(ChannelId, Option<UserId>)> {
        match self.pending {
            Some(Pending::Move(channel, watch)) => Some((channel, watch)),
            _ => None,
        }
    }
}

pub struct AppView {
    backend: Backend,
    settings: Settings,
    model: Model,
    session: Session,
    stage: Stage,
    fields: Fields,

    registering: bool,

    center: Center,
    /// Of the settings.
    tab: Tab,
    notice: Option<String>,
    notice_task: Option<Task<()>>,

    list: ListState,

    /// Of the window, so that it hears Escape.
    focus: gpui::FocusHandle,
    muted: bool,
    deafened: bool,
    nodes: NodesPage,
    devices: (Vec<String>, Vec<String>),
    plugin_ui: PluginUi,
    /// Folders with a plugin, allowed to run or not.
    plugins: Vec<plugins::Installed>,
    /// Plugin files that wait for an answer; the first one is asked about.
    offers: VecDeque<plugins::Offer>,
    /// Name of the plugin that is being unpacked.
    installing: Option<String>,
    /// Folders of the plugins whose new version waits for a restart.
    updated: Vec<String>,
    /// The restart is being offered.
    restarting: bool,

    _subscriptions: Vec<Subscription>,
    _updates: Task<()>,
    _opened: Task<()>,
}

const TYPING_SHOWN: Duration = Duration::from_secs(5);
const TYPING_EVERY: Duration = Duration::from_secs(3);

impl AppView {
    pub fn new(
        settings: Settings,
        notices: Vec<String>,
        backend: Backend,
        mut updates: UnboundedReceiver<Update>,
        mut opened: UnboundedReceiver<Vec<PathBuf>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let fields = Fields {
            server: cx.new(|cx| {
                InputState::new(window, cx).placeholder("chat.example.org").default_value(settings.server.clone())
            }),
            username: cx
                .new(|cx| InputState::new(window, cx).placeholder("Логин").default_value(settings.username.clone())),
            password: cx.new(|cx| InputState::new(window, cx).placeholder("Пароль").masked(true)),
            invite: cx.new(|cx| InputState::new(window, cx).placeholder("Код приглашения")),
            message: cx.new(|cx| InputState::new(window, cx).placeholder("Сообщение")),
            channel: cx.new(|cx| InputState::new(window, cx).placeholder("Название, затем Enter")),
        };
        let mut subscriptions = vec![];
        for field in [&fields.server, &fields.username, &fields.password, &fields.invite] {
            subscriptions.push(cx.subscribe_in(field, window, |this, _, event, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.sign_in(cx);
                }
            }));
        }
        subscriptions.push(cx.subscribe_in(&fields.message, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { .. } => this.send_message(window, cx),
            InputEvent::Change => this.send_typing(cx),
            _ => {}
        }));
        subscriptions.push(cx.subscribe_in(&fields.channel, window, |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.create_channel(window, cx);
            }
        }));

        let updates = cx.spawn_in(window, async move |this, cx| {
            while let Some(first) = updates.recv().await {
                // Drain what is queued, then repaint once.
                let applied = this.update_in(cx, |this, window, cx| {
                    this.update(first, window, cx);
                    while let Ok(next) = updates.try_recv() {
                        this.update(next, window, cx);
                    }
                    cx.notify();
                });
                if applied.is_err() {
                    return;
                }
            }
        });

        let opened = cx.spawn(async move |this, cx| {
            while let Some(files) = opened.recv().await {
                if this.update(cx, |this, cx| this.open_plugin_files(files, cx)).is_err() {
                    return;
                }
            }
        });

        let list = ListState::new(0, ListAlignment::Bottom, px(400.0));
        let weak = cx.weak_entity();
        list.set_scroll_handler(move |event, _, cx| {
            if event.visible_range.start < 8 {
                let _ = weak.update(cx, |this, _| this.load_history(true));
            }
        });

        #[cfg(debug_assertions)]
        script::start(window, cx);
        let mut view = Self {
            backend,
            settings,
            model: Model::default(),
            session: Session::default(),
            stage: Stage::Starting,
            fields,
            registering: false,
            center: Center::Content,
            tab: Tab::Sound,
            notice: None,
            notice_task: None,
            list,
            focus: cx.focus_handle(),
            muted: false,
            deafened: false,
            nodes: NodesPage::default(),
            devices: (vec![], vec![]),
            plugin_ui: PluginUi::default(),
            plugins: vec![],
            offers: VecDeque::new(),
            installing: None,
            updated: vec![],
            restarting: false,
            _subscriptions: subscriptions,
            _updates: updates,
            _opened: opened,
        };
        if !notices.is_empty() {
            view.notify(notices.join("\n"), cx);
        }
        view.sync_plugins(cx);
        view
    }

    // ---- backend → UI ----

    fn update(&mut self, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        match update {
            Update::SignedIn => self.stage = Stage::Main,
            Update::SignedOut(reason) => {
                self.stage = Stage::SignedOut(reason);
                self.clear_viewer(cx);
                self.session = Session::default();
                self.model = Model::default();
                self.center = Center::default();
                self.tab = Tab::default();
                self.fields.message.update(cx, |s, cx| s.set_value("", window, cx));
                self.list.reset(0);
                self.plugin_ui.messages = None;
            }
            Update::Online(online) => self.session.online = online,
            Update::Server(event) => self.server_event(event, window, cx),
            Update::Created(channel) => {
                let id = channel.id;
                if channel.kind == ChannelKind::Text {
                    // The WebSocket may have delivered the channel (or a rename) first.
                    if self.model.channel(id).is_none() {
                        self.model.apply(ServerEvent::ChannelCreated { channel });
                    }
                    self.show_topic(Some(id), window, cx);
                }
            }
            Update::History(HistoryRequest { id, channel, before }, page) => {
                self.change_messages(channel, |model| {
                    if let Some(history) = model.histories.get_mut(&channel) {
                        history.finish(id, before, page);
                    }
                });
            }
            Update::Voice(channel) => {
                self.session.tuned = None;
                if self.session.moving().is_some() {
                    self.session.pending = None;
                }
                self.session.voice = channel.map(|channel| VoiceUi { channel, connected: false });
                self.model.speaking.clear();
                self.session.shown = None;
                self.clear_viewer(cx);
            }
            Update::VoiceConnected => {
                if let Some(v) = &mut self.session.voice {
                    v.connected = true;
                }
                if let Some(user) = self.session.to_watch.take()
                    && self.model.voice.get(&user).is_some_and(|v| v.sharing && self.in_room(v.channel_id))
                {
                    self.watch(user, window, cx);
                }
            }
            Update::Speaking { user, speaking } => {
                if speaking {
                    self.model.speaking.insert(user);
                } else {
                    self.model.speaking.remove(&user);
                }
            }
            Update::Devices { inputs, outputs } => self.devices = (inputs, outputs),
            Update::PluginUi(plugin, event) => self.plugin_event(plugin, event, cx),
            Update::Sharing(shown) => self.session.shown = shown,
            Update::ShareEnded(reason) => {
                self.backend.send(Command::Share(None));
                self.notify(format!("Показ остановлен: {reason}"), cx);
            }
            Update::WatchEnded(reason) => {
                self.clear_viewer(cx);
                self.notify(format!("Просмотр остановлен: {reason}"), cx);
            }
            Update::Picture => {
                if let Some(Watching { surface: Surface::Frames(screen, image), size, .. }) = &mut self.session.watching
                    && let Some(Picture { width, height, data }) = screen.take()
                    && let Some(buffer) = image::RgbaImage::from_raw(width, height, data)
                {
                    let frame = gpui::RenderImage::new(vec![image::Frame::new(buffer)]);
                    if let Some(old) = image.replace(Arc::new(frame)) {
                        cx.drop_image(old, None);
                    }
                    *size = Some((width, height));
                }
            }
            Update::Drawn(user, dimensions) => {
                if let Some(w) =
                    self.session.watching.as_mut().filter(|w| w.user == user && matches!(w.surface, Surface::Native(_)))
                {
                    w.size = Some(dimensions);
                }
            }
            Update::Invite(code) => self.session.invite = Some(code),
            Update::Notice(text) => self.notify(text, cx),
            Update::Meters(meters) => self.nodes.metered(meters),
        }
    }

    fn server_event(&mut self, event: ServerEvent, window: &mut Window, cx: &mut Context<Self>) {
        match &event {
            ServerEvent::Typing { channel_id, user_id } => {
                if Some(*user_id) != self.model.me {
                    self.session.typing.insert(*user_id, (*channel_id, Instant::now()));
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(TYPING_SHOWN).await;
                        let _ = this.update(cx, |_, cx| cx.notify());
                    })
                    .detach();
                }
            }
            ServerEvent::Ready { .. }
            | ServerEvent::ChannelCreated { .. }
            | ServerEvent::ChannelUpdated { .. }
            | ServerEvent::ChannelDeleted { .. } => {
                let ready = matches!(event, ServerEvent::Ready { .. });
                let renamed = matches!(&event, ServerEvent::ChannelUpdated { channel } if Some(channel.id) == self.session.selected);
                self.model.apply(event);
                if ready {
                    self.plugin_ui.messages = None;
                    self.list.reset(0);
                    self.session.typing.clear();
                    self.session.tuned = None;
                }
                let selected = self.session.selected.filter(|id| self.model.channel(*id).is_some());
                if !ready && !renamed && selected.is_some() {
                    return;
                }
                let first = || self.model.channels.iter().find(|c| c.kind == ChannelKind::Text).map(|c| c.id);
                self.show_topic(selected.or_else(first), window, cx);
            }
            ServerEvent::MessageCreated { message: Message { channel_id, .. } }
            | ServerEvent::MessageUpdated { message: Message { channel_id, .. } }
            | ServerEvent::MessageDeleted { channel_id, .. } => {
                let channel = *channel_id;
                if let ServerEvent::MessageCreated { message } = &event {
                    self.session.typing.remove(&message.author_id);
                }
                self.change_messages(channel, |model| model.apply(event));
            }
            ServerEvent::VoiceLeft { user_id } | ServerEvent::VoiceUpdated { state: VoiceState { user_id, .. } } => {
                let user = *user_id;
                self.model.apply(event);
                let here = self.model.voice.get(&user).filter(|v| self.in_room(v.channel_id));
                if self.session.tuned == Some(user) && here.is_none() {
                    self.session.tuned = None;
                }
                if self.watched() == Some(user) && here.is_none_or(|v| !v.sharing) {
                    self.stop_watching(cx);
                }
            }
            ServerEvent::WatchPaused { user_id, paused } => {
                if let Some(w) = self.session.watching.as_mut().filter(|w| w.user == *user_id) {
                    w.paused = *paused;
                }
            }
            _ => self.model.apply(event),
        }
    }

    fn notify(&mut self, text: String, cx: &mut Context<Self>) {
        self.notice = Some(text);
        self.notice_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(6)).await;
            let _ = this.update(cx, |this, cx| {
                this.notice = None;
                cx.notify();
            });
        }));
    }

    // ---- messages ----

    fn load_history(&mut self, older: bool) {
        let Some(channel) = self.session.selected else { return };
        if let Some((id, before)) = self.model.histories.entry(channel).or_default().request(older) {
            self.backend.send(Command::LoadHistory(HistoryRequest { id, channel, before }));
        }
    }

    /// A page can prepend older rows, a live event can append one. Both preserve scroll.
    fn change_messages(&mut self, channel: ChannelId, change: impl FnOnce(&mut Model)) {
        if self.session.selected != Some(channel) {
            return change(&mut self.model);
        }
        let old = self.model.messages(channel);
        let (len, first, last) = (old.len(), old.first().map(|m| m.id), old.last().map(|m| m.id));
        change(&mut self.model);
        self.plugin_ui.messages = None;
        let now = self.model.messages(channel);
        let added = now.len().saturating_sub(len);
        if now.len() == len {
            self.list.remeasure();
        } else if len > 0 && added > 0 && Some(now[len - 1].id) == last {
            self.list.splice(len..len, added);
        } else if len > 0 && added > 0 && Some(now[added].id) == first {
            self.list.splice(0..0, added);
            self.list.remeasure_items(added..added + 1);
        } else {
            self.list.reset(now.len());
        }
    }

    /// There is always one, unless the server has none at all.
    fn show_topic(&mut self, channel: Option<ChannelId>, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.selected != channel {
            let text = self.fields.message.read(cx).value().to_string();
            if let Some(old) = self.session.selected.filter(|id| !text.is_empty() && self.model.channel(*id).is_some())
            {
                self.session.drafts.insert(old, text);
            }
            self.session.selected = channel;
            self.session.typing_sent = None;
            self.plugin_ui.messages = None;
            self.list.reset(channel.map_or(0, |id| self.model.messages(id).len()));
            let draft = channel.and_then(|id| self.session.drafts.remove(&id)).unwrap_or_default();
            self.fields.message.update(cx, |s, cx| s.set_value(draft, window, cx));
        }
        let topic = channel.and_then(|id| self.model.channel(id));
        let hint = topic.map_or("Сообщение".into(), |c| format!("Сообщение в «{}»", c.name));
        self.fields.message.update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        self.load_history(false);
    }

    fn select(&mut self, channel: ChannelId, window: &mut Window, cx: &mut Context<Self>) {
        self.session.chat_hidden = false;
        self.show_topic(Some(channel), window, cx);
        self.fields.message.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    fn send_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content = self.fields.message.read(cx).value().trim().to_owned();
        let Some(channel) = self.session.selected.filter(|_| !content.is_empty()) else { return };
        if !self.session.online {
            return self.notify("Нет связи с сервером, сообщение не отправлено".into(), cx);
        }
        if content.chars().count() > MAX_MESSAGE_CHARS {
            return self.notify(format!("Сообщение длиннее {MAX_MESSAGE_CHARS} символов"), cx);
        }
        self.backend.send(Command::SendMessage(channel, MessageBody { content }));
        self.fields.message.update(cx, |s, cx| s.set_value("", window, cx));
        self.session.typing_sent = None;
        self.list.scroll_to_end();
        cx.notify();
    }

    fn send_typing(&mut self, cx: &mut Context<Self>) {
        let empty = self.fields.message.read(cx).value().is_empty();
        if let Some(channel) = self.session.selected
            && !empty
            && self.session.typing_sent.is_none_or(|t| t.elapsed() > TYPING_EVERY)
        {
            self.session.typing_sent = Some(Instant::now());
            self.backend.send(Command::Typing(channel));
        }
    }

    // ---- account ----

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.stage, Stage::SignedOut(_)) {
            return;
        }
        let read = |field: &Entity<InputState>| field.read(cx).value().to_string();
        let credentials = Credentials {
            server: read(&self.fields.server).trim().to_owned(),
            username: read(&self.fields.username).trim().to_owned(),
            password: read(&self.fields.password),
            register: self.registering.then(|| read(&self.fields.invite)),
        };
        if credentials.username.is_empty() || credentials.password.is_empty() {
            self.stage = Stage::SignedOut(Some("Введите логин и пароль".into()));
            return cx.notify();
        }
        self.settings.server = credentials.server.clone();
        self.settings.username = credentials.username.clone();
        self.save_settings();
        self.stage = Stage::SigningIn;
        self.backend.send(Command::SignIn(credentials));
        cx.notify();
    }

    fn save_settings(&self) {
        self.settings.save();
        self.backend.send(Command::Configure(Box::new(self.settings.clone())));
    }

    // ---- channels ----

    /// Opens or closes the field for a name.
    fn toggle_creating(&mut self, kind: ChannelKind, window: &mut Window, cx: &mut Context<Self>) {
        self.session.creating = (self.session.creating != Some(kind)).then_some(kind);
        self.fields.channel.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    fn create_channel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.fields.channel.read(cx).value().trim().to_owned();
        if name.is_empty() {
            return;
        }
        if let Some(kind) = self.session.creating.take() {
            self.backend.send(Command::CreateChannel(CreateChannel { name, kind }));
        }
        self.fields.channel.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    /// The first click asks. The second one of a double click does not count as an answer.
    fn delete(&mut self, what: Deleting, clicks: usize) {
        if clicks > 1 || !self.session.confirmed(Pending::Delete(what)) {
            return;
        }
        self.backend.send(match what {
            Deleting::Channel(id) => Command::DeleteChannel(id),
            Deleting::Message(id) => Command::DeleteMessage(id),
        });
    }

    /// Dismiss only the first active layer, leaving the call and screen open.
    fn escape(&mut self) -> bool {
        if self.session.pending.take().is_some()
            || self.session.tuned.take().is_some()
            || self.session.creating.take().is_some()
        {
            return true;
        }
        std::mem::take(&mut self.center) != Center::Content
    }

    // ---- voice ----

    fn in_room(&self, channel: ChannelId) -> bool {
        self.session.voice.as_ref().is_some_and(|v| v.channel == channel)
    }

    /// Goes to a room, and there opens somebody's screen.
    fn join_voice(&mut self, channel: ChannelId, watch: Option<UserId>) {
        if self.in_room(channel) {
            return;
        }
        if self.session.shown.is_some() {
            self.session.pending = Some(Pending::Move(channel, watch));
            return;
        }
        self.move_to(channel, watch);
    }

    fn move_to(&mut self, channel: ChannelId, watch: Option<UserId>) {
        self.session.pending = None;
        self.session.to_watch = watch;
        self.backend.send(Command::JoinVoice(channel));
    }

    fn leave_voice(&mut self) {
        self.session.to_watch = None;
        self.backend.send(Command::LeaveVoice);
    }

    fn toggle_muted(&mut self) {
        if self.nodes.check.take().is_some() {
            return;
        }
        // Unmuting while deafened turns the sound back on as well.
        if self.deafened {
            self.deafened = false;
            self.muted = false;
        } else {
            self.muted = !self.muted;
        }
        self.backend.send(Command::SetMuted { muted: self.muted, deafened: self.deafened });
    }

    fn toggle_deafened(&mut self) {
        self.deafened = !self.deafened;
        self.backend.send(Command::SetMuted { muted: self.muted, deafened: self.deafened });
    }

    /// What we show with this plugin.
    fn shown_by(&self, plugin: &str) -> Option<&Request> {
        self.session.shown.as_ref().filter(|(by, _)| *by == plugin).map(|(_, request)| request)
    }

    /// A plugin asks for it: the user has chosen there what to show, or has changed that.
    fn share(&mut self, folder: &'static str, request: Request, sounds: Sounds) {
        if self.session.voice.is_none() {
            return;
        }
        if self.shown_by(folder) == Some(&request) {
            return self.backend.send(Command::ShareSounds(sounds));
        }
        let plugin = sharers(&self.settings.plugins).into_iter().find(|p| p.folder == folder);
        if let Some(stream) = plugin.and_then(|p| Stream::new(p, request, sounds)) {
            self.backend.send(Command::Share(Some(stream)));
        }
    }

    fn set_volume(&mut self, user: UserId, heard: Heard, percent: u32) {
        self.settings.set_volume(user, heard, percent);
        // The next one starts at the new volume.
        self.session.faders.remove(&(user, heard));
        self.save_settings();
    }

    fn fader(&mut self, user: UserId, heard: Heard, cx: &mut Context<Self>) -> Entity<SliderState> {
        const STEP: f32 = 5.0;
        let volume = self.settings.volume(user, heard) as f32;
        let (slider, _) = self.session.faders.entry((user, heard)).or_insert_with(|| {
            let slider = cx.new(|_| SliderState::new().max(Volumes::MAX as f32).step(STEP).default_value(volume));
            let moved = cx.subscribe(&slider, move |this, _, event, cx| {
                match event {
                    // Heard at once, but written down only when it is let go.
                    SliderEvent::Change(to) => {
                        this.settings.set_volume(user, heard, to.end().round() as u32);
                        this.backend.send(Command::Configure(Box::new(this.settings.clone())));
                    }
                    SliderEvent::Release(_) => this.settings.save(),
                }
                cx.notify();
            });
            (slider, moved)
        });
        slider.clone()
    }

    /// Opens somebody's screen, and goes to their room if we are not there.
    fn watch(&mut self, user: UserId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(watcher) = Watcher::find(&self.settings.plugins) else {
            return self.notify(format!("Чтобы смотреть экран, нужен видеоплагин. {}", plugins::INSTALL_VIDEO), cx);
        };
        let Some(room) = self.model.voice.get(&user).map(|v| v.channel_id) else { return };
        if !self.in_room(room) {
            return self.join_voice(room, Some(user));
        }
        if self.session.voice.as_ref().is_some_and(|v| !v.connected) {
            self.session.to_watch = Some(user);
            return;
        }
        self.center = Center::Content;
        match self.open_viewer(watcher, user, window, cx) {
            Ok((viewer, surface)) => {
                self.clear_viewer(cx);
                self.session.watching = Some(Watching { user, size: None, paused: false, surface });
                self.backend.send(Command::Watch(Some((user, viewer))));
            }
            Err(e) => self.notify(format!("Просмотр не запущен: {e}"), cx),
        }
    }

    /// Puts the plugin's view into the window. Without one, because the plugin or
    /// the system has no such thing, we draw the pictures.
    fn open_viewer(
        &self,
        watcher: Watcher,
        user: UserId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(Viewer, Surface), String> {
        // A new one, so that nothing is left in it from the previous viewer.
        let screen = Screen::default();
        let open = |native| watcher.open(native, self.backend.on_shown(user, screen.clone()));
        let viewer = open(true)?;
        let Some(view) = viewer.view() else { return Ok((viewer, Surface::Frames(screen, None))) };
        // SAFETY: we are on the main thread, and the plugin promises a new view
        // of the system's kind.
        match unsafe { NativeView::new(view, window, cx) } {
            Ok(native) => {
                native.set_background(gpui::black(), cx);
                Ok((viewer, Surface::Native(native)))
            }
            Err(e) => {
                tracing::info!("the plugin cannot draw in this window: {e:#}");
                drop(viewer);
                Ok((open(false)?, Surface::Frames(screen, None)))
            }
        }
    }

    fn watched(&self) -> Option<UserId> {
        self.session.watching.as_ref().map(|w| w.user)
    }

    fn clear_viewer(&mut self, cx: &mut Context<Self>) {
        if let Some(Watching { surface: Surface::Frames(_, Some(image)), .. }) = self.session.watching.take() {
            cx.drop_image(image, None);
        }
    }

    fn stop_watching(&mut self, cx: &mut Context<Self>) {
        self.clear_viewer(cx);
        self.backend.send(Command::Watch(None));
    }

    // ---- plugins ----

    fn allow_plugin(&mut self, name: String, cx: &mut Context<Self>) {
        if self.session.confirmed(Pending::Plugin(name.clone(), Ask::Allow)) {
            self.run_plugin(name, cx);
        }
    }

    /// What it has kept stays, in case it is installed again.
    fn remove_plugin(&mut self, name: &str, cx: &mut Context<Self>) {
        if !self.session.confirmed(Pending::Plugin(name.to_owned(), Ask::Remove)) {
            return;
        }
        self.forbid_plugin(name, cx);
        self.updated.retain(|p| p != name);
        if let Err(e) = plugins::uninstall(name) {
            self.notify(format!("Плагин «{name}» не удалился: {e:#}"), cx);
        }
        self.plugins = plugins::list();
    }

    /// Only after the user has agreed.
    fn run_plugin(&mut self, name: String, cx: &mut Context<Self>) {
        match plugins::load(&name) {
            Ok(()) => {
                self.settings.plugins.retain(|p| *p != name);
                self.settings.plugins.push(name);
                self.settings.sound.complete();
                self.save_settings();
                self.sync_plugins(cx);
            }
            Err(e) => self.notify(format!("Плагин «{name}» не загрузился: {e}"), cx),
        }
    }

    fn choose_plugin_files(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Установить".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(files))) = chosen.await {
                let _ = this.update(cx, |this, cx| this.open_plugin_files(files, cx));
            }
        })
        .detach();
    }

    /// Asks about plugin files, however they got here.
    fn open_plugin_files(&mut self, files: Vec<PathBuf>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let opened = cx.background_executor().spawn(async move {
                let open = |f: &PathBuf| {
                    let name = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    plugins::open(f).map_err(|e| format!("«{name}»: {e:#}"))
                };
                files.iter().map(open).collect::<Vec<_>>()
            });
            let opened = opened.await;
            let _ = this.update(cx, |this, cx| {
                let mut failed = vec![];
                for offer in opened {
                    match offer {
                        Ok(offer) => this.offers.push_back(offer),
                        Err(e) => failed.push(e),
                    }
                }
                if !failed.is_empty() {
                    this.notify(failed.join("\n"), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Installs the plugin that is asked about, and runs it.
    fn accept_plugin(&mut self, cx: &mut Context<Self>) {
        let Some(mut offer) = self.offers.pop_front() else { return };
        self.installing = Some(offer.package.manifest.name.clone());
        cx.spawn(async move |this, cx| {
            let work = cx.background_executor().spawn(async move {
                let outcome = plugins::install(&mut offer.package);
                (offer.package.manifest, outcome)
            });
            let (manifest, outcome) = work.await;
            let _ = this.update(cx, |this, cx| {
                this.installing = None;
                match outcome {
                    Ok(plugins::Outcome::Ready) => this.run_plugin(manifest.id, cx),
                    Ok(plugins::Outcome::AfterRestart) => {
                        // Switched on, even if the old version was off.
                        if !this.settings.plugins.contains(&manifest.id) {
                            this.settings.plugins.push(manifest.id.clone());
                            this.save_settings();
                        }
                        this.updated.retain(|p| *p != manifest.id);
                        this.updated.push(manifest.id);
                        this.restarting = true;
                    }
                    Err(e) => this.notify(format!("Плагин «{}» не установился: {e:#}", manifest.name), cx),
                }
                this.plugins = plugins::list();
                cx.notify();
            });
        })
        .detach();
    }

    /// Its nodes and its UI stop at once; the library stays in memory until exit.
    fn forbid_plugin(&mut self, name: &str, cx: &mut Context<Self>) {
        self.settings.plugins.retain(|p| p != name);
        self.save_settings();
        self.sync_plugins(cx);
    }

    fn open_plugins_folder(&mut self, cx: &mut Context<Self>) {
        let opened = plugins::directory().and_then(|dir| {
            std::fs::create_dir_all(&dir)?;
            Ok(dir)
        });
        match opened {
            Ok(dir) => cx.open_with_system(&dir),
            Err(e) => self.notify(format!("Папка плагинов: {e}"), cx),
        }
    }

    fn open_settings(&mut self) {
        self.backend.send(Command::ListDevices);
        self.plugins = plugins::list();
        self.session.pending = None;
        self.center = Center::Settings;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_second_click_on_the_same_action_confirms_it() {
        let mut session = Session::default();
        let remove = || Pending::Delete(Deleting::Message(MessageId(1)));
        assert!(!session.confirmed(remove()));
        assert!(!session.confirmed(Pending::Plugin("pad".into(), Ask::Remove)));
        assert!(!session.confirmed(remove()));
        assert!(session.confirmed(remove()));
        assert!(session.pending.is_none());
    }
}
