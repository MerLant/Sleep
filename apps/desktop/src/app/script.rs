//! Debug builds only: `SLEEP_SCRIPT="join,watch,settings"` performs UI actions
//! one after another, two seconds apart, through the handlers buttons use.

use std::time::Duration;

use gpui::{Context, Window};
use sleep_protocol::ChannelKind;

use super::{AppView, Center};
use crate::backend::Command;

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
                    self.watch(user, cx);
                }
            }
            ("unwatch", _) => self.stop_watching(cx),
            ("picker", _) => self.toggle_share(),
            ("share", _) => {
                if let Some(target) = self.sources.as_ref().and_then(|s| s.first()).map(|s| s.target.clone()) {
                    self.start_share(target);
                }
            }
            ("settings", _) => self.open_settings(),
            ("chat", _) => self.center = Center::Chat,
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
