//! Debug builds only: `SLEEP_SCRIPT="join,watch,settings"` performs UI actions
//! one after another, two seconds apart, through the handlers buttons use.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{Context, ExternalPaths, FileDropEvent, PlatformInput, Window};
use sleep_media_audio::{Extension, Track};
use sleep_media_video::Listen;
use sleep_protocol::ChannelKind;

use super::{AppView, Center};
use crate::backend::Command;
use crate::settings::Heard;

pub fn start(window: &Window, cx: &mut Context<AppView>) {
    let Ok(script) = std::env::var("SLEEP_SCRIPT") else { return };
    cx.spawn_in(window, async move |this, cx| {
        for step in script.split(',') {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            tracing::info!("script: {step}");
            let _ = this.update_in(cx, |this, window, cx| {
                this.step(step, window, cx);
                cx.notify();
            });
        }
    })
    .detach();
}

impl AppView {
    fn step(&mut self, step: &str, window: &mut Window, cx: &mut Context<Self>) {
        match step.split_once(':').unwrap_or((step, "")) {
            ("join", _) => {
                let voice = self.model.channels.iter().find(|c| c.kind == ChannelKind::Voice).map(|c| c.id);
                if let Some(id) = voice {
                    self.join_voice(id);
                }
            }
            ("leave", _) => self.backend.send(Command::LeaveVoice),
            ("watch", _) => {
                let sharer = self.model.voice.values().find(|v| v.sharing && Some(v.user_id) != self.model.me);
                if let Some(user) = sharer.map(|v| v.user_id) {
                    self.watch(user, window, cx);
                }
            }
            ("unwatch", _) => self.stop_watching(cx),
            ("picker", _) => self.toggle_share(),
            ("share", _) => {
                self.chosen = self.chosen.or(Some(0));
                self.start_share();
            }
            // `source:1` chooses the second one, `sound:all` everything that is heard,
            // `sound:Firefox` switches one program.
            ("source", i) => self.chosen = i.parse().ok(),
            ("sound", "all") => self.listen = Some(Listen::Everything),
            ("sound", id) => self.toggle_app(id),
            // Of the watched screen.
            ("volume", percent) => {
                if let (Some(user), Ok(percent)) = (self.watching, percent.parse()) {
                    self.set_volume(user, Heard::Screen, percent);
                }
            }
            // All the volumes of the first of the others.
            ("tune", _) => self.tuned = self.model.voice.keys().copied().filter(|u| Some(*u) != self.model.me).min(),
            // `topic:1` opens the second one.
            ("topic", i) => {
                let mut topics = self.model.channels.iter().filter(|c| c.kind == ChannelKind::Text);
                if let Some(id) = i.parse().ok().and_then(|i| topics.nth(i)).map(|c| c.id) {
                    self.select(id, window, cx);
                }
            }
            ("add", _) => self.adding = !self.adding,
            ("resize", to) => {
                if let Some((w, h)) = to.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))) {
                    window.resize(gpui::size(gpui::px(w), gpui::px(h)));
                }
            }
            ("rooms" | "channels", _) => self.show_channels(cx),
            ("people", _) => self.center = Center::People,
            ("hide-chat", _) => self.chat_hidden = true,
            ("settings", _) => self.open_settings(),
            // `extension:1` switches the second row, `extension-up:1` moves it up.
            ("extension", i) => {
                if let Some(i) = i.parse().ok().filter(|i| *i < self.settings.extensions.len()) {
                    self.switch_extension(Track::Microphone, i, !self.settings.extensions[i].on);
                }
            }
            ("extension-up", i) => {
                if let Some(i) = i.parse().ok().filter(|i| (1..self.settings.extensions.len()).contains(i)) {
                    self.move_extension(Track::Microphone, i, i - 1);
                }
            }
            // Twice in a row, like the button: the first click shows the warning.
            ("plugin", name) => self.allow_plugin(name.to_owned(), cx),
            ("plugin-off", name) => self.forbid_plugin(name),
            // Drops a file onto the window; `accept` agrees to install it.
            ("drop", path) => {
                let position = window.viewport_size().center();
                let paths = ExternalPaths([PathBuf::from(path)].into_iter().collect());
                // Later: the handler wants the view, which is in use now.
                window.defer(cx, move |window, cx| {
                    for event in [FileDropEvent::Entered { position, paths }, FileDropEvent::Submit { position }] {
                        window.dispatch_event(PlatformInput::FileDrop(event), cx);
                    }
                });
            }
            ("accept", _) => self.accept_plugin(cx),
            ("restart", _) => cx.restart(),
            ("quit", _) => cx.quit(),
            // `files:soundpad` opens its files, `file:soundpad/a.mp3` clicks one.
            ("files", id) => {
                if let Some(extension) = Extension::find(id) {
                    self.toggle_files(extension);
                }
            }
            ("file", path) => {
                if let Some((extension, name)) =
                    path.split_once('/').and_then(|(id, name)| Some((Extension::find(id)?, name)))
                {
                    self.backend.send(Command::OpenFile(extension, name.to_owned()));
                }
            }
            ("content", _) => self.center = Center::Content,
            ("mute", _) => self.toggle_muted(),
            ("invite", _) => self.backend.send(Command::CreateInvite),
            ("send", text) => {
                self.fields.message.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
                self.send_message(window, cx);
            }
            _ => {}
        }
    }
}
