//! The window: state, input handling and event processing. Layout is in
//! [`view`].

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
use sleep_media_audio::{Extension, Track};
use sleep_media_video::{Picture, Request, Sounds, Stream, Viewer, Watcher, sharers};
use sleep_protocol::*;
use tokio::sync::mpsc::UnboundedReceiver;

use self::plugin_ui::PluginUi;
use crate::backend::{Backend, Command, Credentials, Screen, Update};
use crate::model::Model;
use crate::plugins;
use crate::settings::{Heard, Settings, Volumes};

#[derive(PartialEq)]
enum Stage {
    /// Trying the remembered login.
    Starting,
    SignedOut,
    Main,
}

/// What is between the list and the messages. If nothing is, messages take its place.
#[derive(PartialEq, Clone, Copy)]
enum Center {
    /// The screen we watch, if any.
    Content,
    /// Everybody on the server.
    People,
    Settings,
    /// A page of the plugin with this folder.
    Page(&'static str),
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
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
    sharing: bool,
}

pub struct AppView {
    backend: Backend,
    settings: Settings,
    model: Model,
    stage: Stage,
    fields: Fields,

    registering: bool,
    busy: bool,
    sign_in_error: Option<String>,

    online: bool,
    selected: Option<ChannelId>,
    /// The one that the message field is for.
    topic: Option<(ChannelId, String)>,
    center: Center,
    /// Of the settings.
    tab: Tab,
    /// `Some` while the field for the name of a new room or topic is open.
    creating: Option<ChannelKind>,
    /// The topic we have created, to be opened when the server has it.
    created: Option<String>,
    /// First click on a bin; the second one deletes.
    deleting: Option<Deleting>,
    /// The room to go to, and whom to watch there: asks first, as our own screen would
    /// no longer be shown.
    moving: Option<(ChannelId, Option<UserId>)>,
    /// Whose screen to open as soon as the room is connected.
    to_watch: Option<UserId>,
    invite: Option<String>,
    notice: Option<String>,
    notice_task: Option<Task<()>>,

    list: ListState,
    /// What `list` currently holds, to turn model changes into splices.
    listed: Vec<MessageId>,
    typing: HashMap<UserId, (ChannelId, Instant)>,
    typing_sent: Option<Instant>,

    voice: Option<VoiceUi>,
    /// Whose menu is open.
    tuned: Option<UserId>,
    /// Of the window, so that it hears Escape.
    focus: gpui::FocusHandle,
    drafts: HashMap<ChannelId, String>,
    /// The screen we watch takes the place of messages, too. Kept for the next one.
    chat_hidden: bool,
    /// The sliders of volumes, made when they are first shown.
    faders: HashMap<(UserId, Heard), (Entity<SliderState>, Subscription)>,
    muted: bool,
    deafened: bool,
    /// What we show, and with which plugin.
    shown: Option<(&'static str, Request)>,
    watching: Option<UserId>,
    /// Size of the picture that is shown.
    picture: Option<(u32, u32)>,
    /// Our connection is too slow for its picture.
    watch_paused: bool,
    /// Where the plugin draws the watched screen, if it does so itself.
    native: Option<NativeView>,
    /// Where it leaves pictures otherwise.
    screen: Screen,
    /// The texture of the picture, if we draw it.
    image: Option<Arc<gpui::RenderImage>>,
    devices: (Vec<String>, Vec<String>),
    plugin_ui: PluginUi,
    /// Folders with a plugin, allowed to run or not.
    plugins: Vec<plugins::Installed>,
    /// The plugin that is asked about; the next click on the same button does it.
    asking: Option<(String, Ask)>,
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
                let _ = weak.update(cx, |this, _| this.load_older());
            }
        });

        #[cfg(debug_assertions)]
        script::start(window, cx);
        backend.send(Command::Resume { server: settings.server.clone() });
        let mut view = Self {
            backend,
            settings,
            model: Model::default(),
            stage: Stage::Starting,
            fields,
            registering: false,
            busy: false,
            sign_in_error: None,
            online: false,
            selected: None,
            topic: None,
            center: Center::Content,
            tab: Tab::Sound,
            creating: None,
            created: None,
            deleting: None,
            moving: None,
            to_watch: None,
            invite: None,
            notice: None,
            notice_task: None,
            list,
            listed: vec![],
            typing: HashMap::new(),
            typing_sent: None,
            voice: None,
            tuned: None,
            focus: cx.focus_handle(),
            drafts: HashMap::new(),
            chat_hidden: false,
            faders: HashMap::new(),
            muted: false,
            deafened: false,
            shown: None,
            watching: None,
            watch_paused: false,
            picture: None,
            native: None,
            screen: Screen::default(),
            image: None,
            devices: (vec![], vec![]),
            plugin_ui: PluginUi::default(),
            plugins: vec![],
            asking: None,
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
            Update::SignedIn => {
                self.stage = Stage::Main;
                // They may belong to another server.
                self.faders.clear();
                self.busy = false;
                self.sign_in_error = None;
            }
            Update::SignedOut { reason } => {
                self.stage = Stage::SignedOut;
                self.busy = false;
                self.sign_in_error = reason;
                self.model = Model::default();
                self.selected = None;
                self.topic = None;
                self.drafts.clear();
                self.chat_hidden = false;
                self.tab = Tab::Sound;
                self.creating = None;
                self.created = None;
                self.deleting = None;
                self.to_watch = None;
                self.center = Center::Content;
                self.invite = None;
                self.tuned = None;
                self.voice = None;
                self.stop_watching(cx);
                self.sync_list();
            }
            Update::Online(online) => self.online = online,
            Update::Server(event) => self.server_event(event, cx),
            Update::History { channel, page } => {
                self.model.add_history(channel, page);
                self.sync_list();
            }
            Update::HistoryFailed(channel) => {
                if let Some(h) = self.model.histories.get_mut(&channel) {
                    h.loading = false;
                }
            }
            Update::Voice(channel) => {
                self.tuned = None;
                self.moving = None;
                self.voice = channel.map(|channel| VoiceUi { channel, connected: false, sharing: false });
                self.model.speaking.clear();
                if channel.is_none() {
                    self.stop_watching(cx);
                }
            }
            Update::VoiceConnected => {
                if let Some(v) = &mut self.voice {
                    v.connected = true;
                }
                if let Some(user) = self.to_watch.take()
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
            Update::Sharing(sharing) => {
                if !sharing {
                    self.shown = None;
                }
                if let Some(v) = &mut self.voice {
                    v.sharing = sharing;
                }
            }
            Update::ShareEnded(reason) => {
                self.backend.send(Command::Share(None));
                self.notify(format!("Показ остановлен: {reason}"), cx);
            }
            Update::WatchEnded(reason) => {
                self.stop_watching(cx);
                self.notify(format!("Просмотр остановлен: {reason}"), cx);
            }
            Update::Picture => {
                if self.watching.is_some()
                    && let Some(picture) = self.screen.take()
                {
                    self.show(picture, cx);
                }
            }
            Update::Drawn(user, size) => {
                if self.watching == Some(user) && self.native.is_some() {
                    self.picture = Some(size);
                }
            }
            Update::Invite(code) => self.invite = Some(code),
            Update::Notice(text) => self.notify(text, cx),
        }
    }

    fn server_event(&mut self, event: ServerEvent, cx: &mut Context<Self>) {
        match &event {
            ServerEvent::Typing { channel_id, user_id } => {
                if Some(*user_id) != self.model.me {
                    self.typing.insert(*user_id, (*channel_id, Instant::now()));
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(TYPING_SHOWN).await;
                        let _ = this.update(cx, |_, cx| cx.notify());
                    })
                    .detach();
                }
            }
            ServerEvent::MessageCreated { message } => {
                self.typing.remove(&message.author_id);
            }
            ServerEvent::VoiceLeft { user_id } if self.watching == Some(*user_id) => self.stop_watching(cx),
            ServerEvent::VoiceUpdated { state } if !state.sharing && self.watching == Some(state.user_id) => {
                self.stop_watching(cx);
            }
            ServerEvent::WatchPaused { user_id, paused } if self.watching == Some(*user_id) => {
                self.watch_paused = *paused;
            }
            _ => {}
        }
        let edited = matches!(event, ServerEvent::MessageUpdated { .. });
        let created = match &event {
            ServerEvent::ChannelCreated { channel }
                if channel.kind == ChannelKind::Text && self.created.as_ref() == Some(&channel.name) =>
            {
                self.created = None;
                Some(channel.id)
            }
            _ => None,
        };
        self.model.apply(event);
        if self.tuned.is_some_and(|id| {
            self.model
                .voice
                .get(&id)
                .is_none_or(|v| Some(v.channel_id) != self.voice.as_ref().map(|voice| voice.channel))
        }) {
            self.tuned = None;
        }
        if edited {
            self.list.remeasure();
        }
        let selected = created.or(self.selected).filter(|id| self.model.channel(*id).is_some());
        let first = || self.model.channels.iter().find(|c| c.kind == ChannelKind::Text).map(|c| c.id);
        self.show_topic(selected.or_else(first));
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

    /// Uploads the picture as a texture, and frees the previous one.
    fn show(&mut self, picture: Picture, cx: &mut Context<Self>) {
        let Picture { width, height, data } = picture;
        let buffer = image::RgbaImage::from_raw(width, height, data);
        let image = buffer.map(|b| Arc::new(gpui::RenderImage::new(vec![image::Frame::new(b)])));
        if let Some(old) = std::mem::replace(&mut self.image, image) {
            cx.drop_image(old, None);
        }
        self.picture = Some((width, height));
    }

    // ---- messages ----

    /// Loads the first page of the selected channel and marks it as read.
    fn open_history(&mut self) {
        let Some(channel) = self.selected else { return };
        if !self.panel_hidden() {
            self.model.unread.remove(&channel);
        }
        let h = self.model.histories.entry(channel).or_default();
        if !h.loaded && !h.loading {
            h.loading = true;
            self.backend.send(Command::LoadHistory { channel, before: None });
        }
    }

    fn load_older(&mut self) {
        let Some(channel) = self.selected else { return };
        let Some(h) = self.model.histories.get_mut(&channel) else { return };
        if h.loaded && !h.loading && !h.complete {
            h.loading = true;
            self.backend.send(Command::LoadHistory { channel, before: h.messages.first().map(|m| m.id) });
        }
    }

    /// Keeps the scroll position when messages are added at either end.
    fn sync_list(&mut self) {
        let history = self.selected.and_then(|id| self.model.histories.get(&id));
        let now: Vec<MessageId> = history.map(|h| h.messages.iter().map(|m| m.id).collect()).unwrap_or_default();
        let old = &self.listed;
        if now == *old {
            return;
        }
        let added = now.len().saturating_sub(old.len());
        if !old.is_empty() && now.starts_with(old) {
            self.list.splice(old.len()..old.len(), added);
        } else if !old.is_empty() && now.ends_with(old) {
            self.list.splice(0..0, added);
            // The former first row may now continue its author's group.
            self.list.remeasure_items(added..added + 1);
        } else {
            self.list.reset(now.len());
        }
        self.listed = now;
    }

    fn panel_hidden(&self) -> bool {
        self.chat_hidden && self.watching.is_some() && self.center == Center::Content
    }

    /// There is always one, unless the server has none at all.
    fn show_topic(&mut self, channel: Option<ChannelId>) {
        if self.selected != channel {
            self.selected = channel;
            self.typing_sent = None;
            self.listed.clear();
            self.list.reset(0);
        }
        self.open_history();
        self.sync_list();
    }

    fn select(&mut self, channel: ChannelId, window: &mut Window, cx: &mut Context<Self>) {
        self.chat_hidden = false;
        self.show_topic(Some(channel));
        self.fields.message.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// The field says where the message goes, and every topic has a draft of its own.
    fn name_topic(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let topic = self.selected.and_then(|id| self.model.channel(id)).map(|c| (c.id, c.name.clone()));
        if self.topic == topic {
            return;
        }
        let id = |topic: &Option<(ChannelId, String)>| topic.as_ref().map(|t| t.0);
        let (old, new) = (id(&self.topic), id(&topic));
        if old != new {
            let text = self.fields.message.read(cx).value().to_string();
            if let Some(old) = old.filter(|_| !text.is_empty()) {
                self.drafts.insert(old, text);
            }
            let draft = new.and_then(|id| self.drafts.remove(&id)).unwrap_or_default();
            self.fields.message.update(cx, |s, cx| s.set_value(draft, window, cx));
        }
        let hint = topic.as_ref().map_or("Сообщение".into(), |(_, name)| format!("Сообщение в «{name}»"));
        self.fields.message.update(cx, |s, cx| s.set_placeholder(hint, window, cx));
        self.topic = topic;
    }

    fn send_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content = self.fields.message.read(cx).value().trim().to_owned();
        let Some(channel) = self.selected.filter(|_| !content.is_empty()) else { return };
        if !self.online {
            return self.notify("Нет связи с сервером, сообщение не отправлено".into(), cx);
        }
        if content.chars().count() > MAX_MESSAGE_CHARS {
            return self.notify(format!("Сообщение длиннее {MAX_MESSAGE_CHARS} символов"), cx);
        }
        self.backend.send(Command::SendMessage { channel, content });
        self.fields.message.update(cx, |s, cx| s.set_value("", window, cx));
        self.typing_sent = None;
        self.list.scroll_to_end();
        cx.notify();
    }

    fn send_typing(&mut self, cx: &mut Context<Self>) {
        let empty = self.fields.message.read(cx).value().is_empty();
        if let Some(channel) = self.selected
            && !empty
            && self.typing_sent.is_none_or(|t| t.elapsed() > TYPING_EVERY)
        {
            self.typing_sent = Some(Instant::now());
            self.backend.send(Command::Typing(channel));
        }
    }

    // ---- account ----

    fn sign_in(&mut self, cx: &mut Context<Self>) {
        if self.busy {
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
            self.sign_in_error = Some("Введите логин и пароль".into());
            return cx.notify();
        }
        self.settings.server = credentials.server.clone();
        self.settings.username = credentials.username.clone();
        self.save_settings();
        self.busy = true;
        self.sign_in_error = None;
        self.backend.send(Command::SignIn(credentials));
        cx.notify();
    }

    fn save_settings(&self) {
        self.settings.save();
        self.backend.send(Command::Configure(self.settings.clone()));
    }

    // ---- channels ----

    /// Opens or closes the field for a name.
    fn toggle_creating(&mut self, kind: ChannelKind, window: &mut Window, cx: &mut Context<Self>) {
        self.creating = (self.creating != Some(kind)).then_some(kind);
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
        if let Some(kind) = self.creating.take() {
            self.created = (kind == ChannelKind::Text).then(|| name.clone());
            self.backend.send(Command::CreateChannel { name, kind });
        }
        self.fields.channel.update(cx, |s, cx| s.set_value("", window, cx));
        cx.notify();
    }

    /// The first click asks. The second one of a double click does not count as an answer.
    fn delete(&mut self, what: Deleting, clicks: usize) {
        if clicks > 1 {
            return;
        }
        if self.deleting.take() != Some(what) {
            self.deleting = Some(what);
            return;
        }
        self.backend.send(match what {
            Deleting::Channel(id) => Command::DeleteChannel(id),
            Deleting::Message(id) => Command::DeleteMessage(id),
        });
    }

    /// Closes what was opened last. Neither the call nor the screen we watch: they are not
    /// in the way of anything.
    fn escape(&mut self) -> bool {
        if self.deleting.is_some() || self.moving.is_some() {
            (self.deleting, self.moving) = (None, None);
        } else if self.tuned.is_some() {
            self.tuned = None;
        } else if self.creating.is_some() {
            self.creating = None;
        } else if self.center != Center::Content {
            self.center = Center::Content;
        } else {
            return false;
        }
        true
    }

    // ---- voice ----

    fn in_room(&self, channel: ChannelId) -> bool {
        self.voice.as_ref().is_some_and(|v| v.channel == channel)
    }

    /// Goes to a room, and there opens somebody's screen.
    fn join_voice(&mut self, channel: ChannelId, watch: Option<UserId>) {
        if self.in_room(channel) {
            return;
        }
        if self.voice.as_ref().is_some_and(|v| v.sharing) {
            self.moving = Some((channel, watch));
            return;
        }
        self.move_to(channel, watch);
    }

    fn move_to(&mut self, channel: ChannelId, watch: Option<UserId>) {
        self.moving = None;
        self.to_watch = watch;
        self.backend.send(Command::JoinVoice(channel));
    }

    fn leave_voice(&mut self) {
        self.to_watch = None;
        self.backend.send(Command::LeaveVoice);
    }

    fn toggle_muted(&mut self) {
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
        self.shown.as_ref().filter(|(by, _)| *by == plugin).map(|(_, request)| request)
    }

    /// A plugin asks for it: the user has chosen there what to show, or has changed that.
    fn share(&mut self, folder: &'static str, request: Request, sounds: Sounds) {
        let plugin = sharers(&self.settings.plugins).into_iter().find(|p| p.folder == folder);
        let stream = plugin.and_then(|p| Stream::new(p, request.clone(), sounds.clone()));
        let (Some(stream), Some(_)) = (stream, &self.voice) else { return };
        if self.shown_by(folder) == Some(&request) {
            return self.backend.send(Command::ShareSounds(sounds));
        }
        self.shown = Some((folder, request));
        self.backend.send(Command::Share(Some(stream)));
    }

    fn set_volume(&mut self, user: UserId, heard: Heard, percent: u32) {
        self.settings.set_volume(user, heard, percent);
        // The next one starts at the new volume.
        self.faders.remove(&(user, heard));
        self.save_settings();
    }

    fn fader(&mut self, user: UserId, heard: Heard, cx: &mut Context<Self>) -> Entity<SliderState> {
        const STEP: f32 = 5.0;
        let volume = self.settings.volume(user, heard) as f32;
        let (slider, _) = self.faders.entry((user, heard)).or_insert_with(|| {
            let slider = cx.new(|_| SliderState::new().max(Volumes::MAX as f32).step(STEP).default_value(volume));
            let moved = cx.subscribe(&slider, move |this, _, event, cx| {
                match event {
                    // Heard at once, but written down only when it is let go.
                    SliderEvent::Change(to) => {
                        this.settings.set_volume(user, heard, to.end().round() as u32);
                        this.backend.send(Command::Configure(this.settings.clone()));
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
        if self.voice.as_ref().is_some_and(|v| !v.connected) {
            self.to_watch = Some(user);
            return;
        }
        self.stop_watching(cx);
        self.center = Center::Content;
        match self.open_viewer(watcher, user, window, cx) {
            Ok(viewer) => {
                self.watching = Some(user);
                self.backend.send(Command::Watch(Some((user, viewer))));
            }
            Err(e) => self.notify(format!("Просмотр не запущен: {e}"), cx),
        }
    }

    /// Puts the plugin's view into the window. Without one, because the plugin or
    /// the system has no such thing, we draw the pictures.
    fn open_viewer(
        &mut self,
        watcher: Watcher,
        user: UserId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<Viewer, String> {
        // A new one, so that nothing is left in it from the previous viewer.
        self.screen = Screen::default();
        let open = |native| watcher.open(native, self.backend.on_shown(user, self.screen.clone()));
        let viewer = open(true)?;
        let Some(view) = viewer.view() else { return Ok(viewer) };
        // SAFETY: we are on the main thread, and the plugin promises a new view
        // of the system's kind.
        match unsafe { NativeView::new(view, window, cx) } {
            Ok(native) => {
                native.set_background(gpui::black(), cx);
                self.native = Some(native);
                Ok(viewer)
            }
            Err(e) => {
                tracing::info!("the plugin cannot draw in this window: {e:#}");
                drop(viewer);
                open(false)
            }
        }
    }

    fn stop_watching(&mut self, cx: &mut Context<Self>) {
        self.watch_paused = false;
        self.picture = None;
        self.native = None;
        if let Some(old) = self.image.take() {
            cx.drop_image(old, None);
        }
        if self.watching.take().is_some() {
            self.backend.send(Command::Watch(None));
        }
    }

    fn switch_extension(&mut self, track: Track, index: usize, on: bool) {
        self.settings.slots_mut(track)[index].on = on;
        self.save_settings();
    }

    fn move_extension(&mut self, track: Track, from: usize, to: usize) {
        self.settings.slots_mut(track).swap(from, to);
        self.save_settings();
    }

    fn set_value(&mut self, track: Track, index: usize, param: &str, value: f32) {
        let Some(slot) = self.settings.slots_mut(track).get_mut(index) else { return };
        let params = Extension::find(&slot.id).map_or(&[][..], |e| e.params);
        let Some(param) = params.iter().find(|p| p.id == param) else { return };
        let values = &mut slot.values;
        values.insert(param.id.into(), param.repair(Some(value)));
        self.save_settings();
    }

    // ---- plugins ----

    fn allow_plugin(&mut self, name: String, cx: &mut Context<Self>) {
        if self.asked(&name, Ask::Allow) {
            self.run_plugin(name, cx);
        }
    }

    /// What it has kept stays, in case it is installed again.
    fn remove_plugin(&mut self, name: &str, cx: &mut Context<Self>) {
        if !self.asked(name, Ask::Remove) {
            return;
        }
        self.forbid_plugin(name, cx);
        self.updated.retain(|p| p != name);
        if let Err(e) = plugins::uninstall(name) {
            self.notify(format!("Плагин «{name}» не удалился: {e:#}"), cx);
        }
        self.plugins = plugins::list();
    }

    /// Whether this has been asked already. Otherwise it is now.
    fn asked(&mut self, plugin: &str, ask: Ask) -> bool {
        let question = Some((plugin.to_owned(), ask));
        let asked = self.asking == question;
        self.asking = question.filter(|_| !asked);
        asked
    }

    /// Only after the user has agreed.
    fn run_plugin(&mut self, name: String, cx: &mut Context<Self>) {
        match plugins::load(&name) {
            Ok(()) => {
                self.settings.plugins.retain(|p| *p != name);
                self.settings.plugins.push(name);
                self.settings.complete_extensions();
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
        self.asking = None;
        self.center = Center::Settings;
    }
}
