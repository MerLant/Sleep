//! Debug builds only: `SLEEP_SCRIPT="join,watch,settings"` performs UI actions
//! one after another, through the handlers buttons use. They are two seconds apart, or
//! `SLEEP_SCRIPT_PAUSE` milliseconds.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    Context, ExternalPaths, FileDropEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput,
    ScrollDelta, ScrollEvent, TouchPhase, Window,
};
use sleep_client::Command;
use sleep_client::settings::Heard;
use sleep_media_audio::Check;
use sleep_media_audio::graph::Wire;
use sleep_plugin::ui::{Input, View};
use sleep_protocol::ChannelKind;

use super::{AppView, Center, Tab};

pub fn start(window: &Window, cx: &mut Context<AppView>) {
    let Ok(script) = std::env::var("SLEEP_SCRIPT") else { return };
    let pause = std::env::var("SLEEP_SCRIPT_PAUSE").ok().and_then(|p| p.parse().ok()).unwrap_or(2000);
    cx.spawn_in(window, async move |this, cx| {
        for step in script.split(',') {
            cx.background_executor().timer(Duration::from_millis(pause)).await;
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
                let voice = self.client.model.channels.iter().find(|c| c.kind == ChannelKind::Voice).map(|c| c.id);
                if let Some(id) = voice {
                    self.join_voice(id, None);
                }
            }
            ("leave", _) => self.leave_voice(),
            ("watch", _) => {
                let sharer =
                    self.client.model.voice.values().find(|v| v.sharing && Some(v.user_id) != self.client.model.me);
                if let Some(user) = sharer.map(|v| v.user_id) {
                    self.watch(user, window, cx);
                }
            }
            ("unwatch", _) => self.stop_watching(cx),
            // Things of plugins: `click:Без звука` clicks the first one whose name begins
            // so, and `set:cursor=0` or `type:name=text` changes the one with this id.
            ("click", name) => {
                let found = self.plugin_views().into_iter().find_map(|(owner, view)| {
                    let id = view.find(|text| text.starts_with(name))?;
                    Some((owner, id.to_owned()))
                });
                if let Some((owner, id)) = found {
                    self.view_input(&owner, &id, Input::Click);
                }
            }
            ("set" | "type", to) => {
                let Some((id, value)) = to.split_once('=') else { return };
                let input = match value.parse() {
                    Ok(value) if step.starts_with("set") => Input::Value(value),
                    _ => Input::Text(value.to_owned()),
                };
                let has = |view: &View| {
                    let mut has = false;
                    view.walk(&mut |v| has |= v.id.as_deref() == Some(id));
                    has
                };
                if let Some((owner, _)) = self.plugin_views().into_iter().find(|(_, view)| has(view)) {
                    self.view_input(&owner, id, input);
                }
            }
            // Of the watched screen.
            ("volume", percent) => {
                if let (Some(user), Ok(percent)) = (self.watched(), percent.parse()) {
                    self.set_volume(user, Heard::Screen, percent);
                }
            }
            // All the volumes of the first of the others.
            ("tune", _) => {
                self.session.tuned =
                    self.client.model.voice.keys().copied().filter(|u| Some(*u) != self.client.model.me).min()
            }
            // `topic:1` opens the second one.
            ("topic", i) => {
                let mut topics = self.client.model.channels.iter().filter(|c| c.kind == ChannelKind::Text);
                if let Some(id) = i.parse().ok().and_then(|i| topics.nth(i)).map(|c| c.id) {
                    self.select(id, window, cx);
                }
            }
            ("add", _) => self.toggle_creating(ChannelKind::Text, window, cx),
            ("create", name) => {
                self.fields.channel.update(cx, |s, cx| s.set_value(name.to_owned(), window, cx));
                self.create_channel(window, cx);
            }
            ("escape", _) => drop(self.escape()),
            ("resize", to) => {
                if let Some((w, h)) = to.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))) {
                    window.resize(gpui::size(gpui::px(w), gpui::px(h)));
                }
            }
            ("people", _) => self.center = Center::People,
            ("hide-chat", _) => self.session.chat_hidden = true,
            // `settings:plugins` opens that tab.
            ("settings", tab) => {
                self.open_settings();
                self.tab = match tab {
                    "plugins" => Tab::Plugins,
                    "account" => Tab::Account,
                    _ => Tab::Sound,
                };
            }
            // Nodes: `node:rn_noise` adds or removes it, `select:rn_noise` opens
            // its settings, `wire:in:0 > out:0` connects or disconnects, and
            // `put:clarity=in:0 > rn_noise:0` moves it there.
            ("node", id) => match self.client.settings().sound.slot(id) {
                Some(slot) if slot.on => self.remove_node(id),
                _ => self.add_node(id, None),
            },
            ("select", id) => self.select_node(id),
            ("wire", wire) => {
                let Ok(wire) = Wire::try_from(wire.to_owned()) else { return };
                if self.client.settings().sound.wires.contains(&wire) {
                    self.disconnect(&wire);
                } else {
                    self.connect(wire, cx);
                }
            }
            ("put", to) => {
                if let Some((id, Ok(wire))) = to.split_once('=').map(|(id, wire)| (id, Wire::try_from(wire.to_owned())))
                {
                    self.put_node(id, &wire);
                }
            }
            // `check`, `check:voices`, `check:silent` or `check:off`.
            ("check", what) => {
                self.nodes.check =
                    (what != "off").then_some(Check { as_other: what == "voices", hear: what != "silent" });
            }
            // `scroll:400` moves the settings down, `slide:400` the nodes.
            ("slide", x) => self.nodes.slide(x.parse().unwrap_or(0.0)),
            ("scroll", y) => {
                self.nodes.scroll.set_offset(gpui::point(gpui::px(0.0), gpui::px(-y.parse().unwrap_or(0.0))))
            }
            // Twice in a row, like the button: the first click shows the warning.
            ("plugin", name) => self.allow_plugin(name.to_owned(), cx),
            ("plugin-remove", name) => self.remove_plugin(name, cx),
            ("plugin-off", name) => self.forbid_plugin(name),
            // For a window that nobody sees: it is not drawn, so a screenshot is no help.
            ("state", _) => {
                let voice = self.client.model.room.map(|r| (r.channel.0, r.connected, self.client.plugins.streaming()));
                let watching = self.watched().map(|u| u.0);
                let moving = self.session.moving().map(|(room, watch)| (room.0, watch.map(|u| u.0)));
                tracing::info!(?voice, ?watching, ?moving, picture = ?self.session.watching.as_ref().and_then(|w| w.size), "state");
            }
            // `key:escape` presses the key.
            ("key", key) => {
                let key = gpui::Keystroke { key: key.into(), ..Default::default() };
                window.defer(cx, move |window, cx| _ = window.dispatch_keystroke(key, cx));
            }
            // `swipe:700x300-40x3` is a touchpad gesture there: ten events that move what is
            // under the pointer 40 left and 3 up each. Tells how far the settings and the
            // nodes of the microphone have moved.
            ("swipe", what) => {
                let pair = |p: &str| {
                    let (x, y) = p.split_once('x')?;
                    Some(gpui::point(gpui::px(x.parse().ok()?), gpui::px(y.parse().ok()?)))
                };
                let Some((position, by)) = what.split_once('-').and_then(|(a, b)| Some((pair(a)?, pair(b)?))) else {
                    return;
                };
                let offsets = self.nodes.offsets();
                window.defer(cx, move |window, cx| {
                    window.draw(cx).clear(cx);
                    let moved = MouseMoveEvent { position, pressed_button: None, ..Default::default() };
                    window.dispatch_event(PlatformInput::MouseMove(moved), cx);
                    for n in 0..10 {
                        let touch_phase = if n == 0 { TouchPhase::Started } else { TouchPhase::Moved };
                        let delta = ScrollDelta::Pixels(gpui::point(-by.x, -by.y));
                        let event = ScrollEvent { position, delta, touch_phase, ..Default::default() };
                        window.dispatch_event(PlatformInput::Scroll(event), cx);
                        window.draw(cx).clear(cx);
                    }
                    let [page, nodes] = offsets.map(|s| (s.offset(), s.max_offset()));
                    tracing::info!(?page, ?nodes, "swiped, offsets and their limits");
                });
            }
            // `double:100x300` is a double click.
            // `mouse:100x300-400x500` presses the button at the first point and lets it go at
            // the last one; with one point it is a click.
            (clicks @ ("mouse" | "double"), points) => {
                let point = |p: &str| {
                    let (x, y) = p.split_once('x')?;
                    Some(gpui::point(gpui::px(x.parse().ok()?), gpui::px(y.parse().ok()?)))
                };
                let times = if clicks == "double" { 2 } else { 1 };
                let points: Vec<_> = points.split('-').filter_map(point).collect();
                window.defer(cx, move |window, cx| {
                    let (Some(&first), Some(&last)) = (points.first(), points.last()) else { return };
                    let button = MouseButton::Left;
                    let moved = |position| MouseMoveEvent { position, pressed_button: None, ..Default::default() };
                    let held = |position| MouseMoveEvent { pressed_button: Some(button), ..moved(position) };
                    window.draw(cx).clear(cx);
                    window.dispatch_event(PlatformInput::MouseMove(moved(first)), cx);
                    for click_count in 1..=times {
                        let down = MouseDownEvent { button, position: first, click_count, ..Default::default() };
                        let up = MouseUpEvent { button, position: last, click_count, ..Default::default() };
                        window.dispatch_event(PlatformInput::MouseDown(down), cx);
                        for &position in &points {
                            window.dispatch_event(PlatformInput::MouseMove(held(position)), cx);
                        }
                        window.dispatch_event(PlatformInput::MouseUp(up), cx);
                        // The second one hits what the first has changed.
                        window.draw(cx).clear(cx);
                    }
                });
            }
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
            ("content", _) => self.center = Center::Content,
            ("mute", _) => self.toggle_muted(),
            ("invite", _) => self.client.send(Command::CreateInvite),
            ("send", text) => {
                self.fields.message.update(cx, |s, cx| s.set_value(text.to_owned(), window, cx));
                self.send_message(window, cx);
            }
            _ => {}
        }
    }
}
