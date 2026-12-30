//! Draws what plugins describe as [`View`]s, tells them what there is, and does what they
//! ask for. Everything a plugin can do passes through [`AppView::plugin_action`].

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    AnyElement, Bounds, ContentMask, DispatchPhase, Div, Entity, FontWeight, HitboxBehavior, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PathBuilder, PathPromptOptions, Pixels, Point, SharedString,
    Stateful, Subscription, Window, canvas, div, fill, img, point, px, rgba, size,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input as InputField, InputEvent, InputState};
use gpui_component::slider::{Slider, SliderEvent, SliderState};
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable, Selectable, Sizable};
use sleep_media_audio::{Control, Extension};
use sleep_plugin::ui::{self, Align, Color, Image, Input, Look, Pointer, Region, Shape, Side, Style, View, What};
use sleep_plugin::{Action, sound, state, stream};
use sleep_plugin_host::host::{Beside, Event, Host, Parts};
use sleep_plugin_host::loader::{Plugin, loaded};
use sleep_plugin_host::nodes;
use sleep_plugin_host::viewer::Watcher;
use sleep_protocol::ChannelKind;
use sleep_ui::{color, icon};

use super::{AppView, Center, Stage};
use crate::backend::Command;
use crate::plugins;

type Cx<'a> = gpui::Context<'a, AppView>;

/// Who gets to know what the user does with a [`View`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Owner {
    /// The plugin with this folder.
    Plugin(&'static str),
    /// The settings of the node with this id in the graph.
    Node(Arc<str>),
}

/// What a plugin says about a value that the user is changing arrives late. It must
/// not undo what the user has done in the meantime.
struct Echo<T> {
    /// What the plugin has said last.
    said: T,
    /// What it has been told since.
    sent: VecDeque<T>,
}

impl<T: Clone + PartialEq> Echo<T> {
    fn new(said: T) -> Self {
        Self { said, sent: VecDeque::new() }
    }

    /// Whether the user has changed it to this, and the plugin has to know.
    fn send(&mut self, value: T) -> bool {
        // It comes from the plugin, or nothing has changed.
        if *self.sent.back().unwrap_or(&self.said) == value {
            return false;
        }
        // A plugin may never answer.
        if self.sent.len() == 256 {
            self.sent.pop_front();
        }
        self.sent.push_back(value);
        true
    }

    /// Whether the plugin wants another value than the user has set.
    fn says(&mut self, value: &T) -> bool {
        if *value == self.said {
            return false;
        }
        self.said = value.clone();
        if let Some(i) = self.sent.iter().position(|s| s == value) {
            self.sent.drain(..=i);
            return false;
        }
        self.sent.clear();
        true
    }
}

/// Elements that keep something between two pictures, by the id the plugin gave them.
enum Widget {
    Field { state: Entity<InputState>, echo: Echo<String>, _changed: Subscription },
    Slider { state: Entity<SliderState>, echo: Echo<f32>, range: [f32; 3], _changed: Subscription },
}

type WidgetId = (Owner, String);

/// A plugin that is switched on.
struct Running {
    plugin: &'static Plugin,
    host: Host,
    /// If it can show what others stream.
    watcher: Option<Watcher>,
}

/// Everything [`AppView`] keeps for plugins.
#[derive(Default)]
pub struct PluginUi {
    /// In the order in which the plugins were switched on.
    running: Vec<Running>,
    parts: Parts,
    widgets: HashMap<WidgetId, Widget>,
    /// Textures by the address of their pixels, which are kept so that no others get it.
    pictures: HashMap<*const u8, (Arc<[u8]>, Arc<gpui::RenderImage>)>,
    /// Views have changed, `widgets` and `pictures` have not yet.
    stale: bool,
    /// The canvas the mouse button went down on.
    pressed: Option<WidgetId>,
    pub(super) messages: Option<Arc<[state::Message]>>,
}

impl AppView {
    // ---- the plugins ----

    /// Starts and stops them as the settings say.
    pub fn sync_plugins(&mut self, cx: &mut Cx) {
        let mut old = std::mem::take(&mut self.plugin_ui.running);
        for plugin in loaded(&self.settings.plugins) {
            let running = match old.iter().position(|r| r.plugin.folder == plugin.folder) {
                Some(i) => old.swap_remove(i),
                None => {
                    let data = match plugins::data(&plugin.folder) {
                        Ok(data) => data,
                        Err(e) => {
                            self.notify(format!("Плагин «{}» не запущен: {e}", plugin.folder), cx);
                            continue;
                        }
                    };
                    let host = Host::start(plugin, data, self.backend.on_plugin(&plugin.folder));
                    Running { plugin, host, watcher: None }
                }
            };
            self.plugin_ui.running.push(running);
        }
        if let Center::Page(folder, _) = &self.center
            && self.host(folder).is_none()
        {
            self.center = Center::Content;
        }
        self.stop_orphaned_stream();
        self.collect_parts();
        cx.notify();
    }

    /// Only the plugin has the button that stops it.
    fn stop_orphaned_stream(&mut self) {
        if self.session.streaming.is_some_and(|(folder, _)| self.host(folder).is_none()) {
            self.stop_streaming();
        }
    }

    fn stop_streaming(&mut self) {
        self.session.streaming = None;
        self.backend.send(Command::Stream(None));
    }

    fn host(&self, folder: &str) -> Option<&Host> {
        self.plugin_ui.running.iter().find(|r| r.plugin.folder == folder).map(|r| &r.host)
    }

    /// The plugin that was switched on last, if several can: what the user has just added is
    /// what they want.
    pub(super) fn watcher(&self) -> Option<Watcher> {
        self.plugin_ui.running.iter().rev().find_map(|r| r.watcher)
    }

    fn collect_parts(&mut self) {
        let parts = Parts::collect(self.plugin_ui.running.iter().map(|r| (r.plugin.folder.as_str(), &r.host)));
        if !parts.same_messages(&self.plugin_ui.parts) {
            self.list.remeasure();
        }
        self.plugin_ui.parts = parts;
        self.plugin_ui.stale = true;
    }

    pub fn plugin_event(&mut self, folder: &'static str, event: Event, cx: &mut Cx) {
        // Its last words, after it was switched off.
        let running = &mut self.plugin_ui.running;
        let Some(i) = running.iter().position(|r| r.plugin.folder == folder) else { return };
        match event {
            Event::Shown(parts) => {
                running[i].host.show(parts);
                self.collect_parts();
            }
            Event::Failed(e) => {
                running.remove(i);
                self.stop_orphaned_stream();
                self.collect_parts();
                self.close_page(folder);
                self.notify(format!("Плагин «{folder}» остановлен: {e}"), cx);
            }
            Event::Action(action) => self.plugin_action(i, action, cx),
        }
    }

    /// The only way for a plugin to change something: one function for each of its doors.
    fn plugin_action(&mut self, running: usize, action: Action, cx: &mut Cx) {
        let plugin = self.plugin_ui.running[running].plugin;
        match action {
            Action::Ui(action) => self.ui_action(&plugin.folder, action, cx),
            Action::Sound(action) => self.sound_action(plugin, action, cx),
            Action::Stream(stream::Action::Watch(watch)) => {
                self.plugin_ui.running[running].watcher = Some(Watcher::new(plugin, watch));
            }
            Action::Stream(stream::Action::Start { room, feed }) => {
                // The room it was meant for. Otherwise it ends here, as `feed` is dropped.
                if self.session.voice.as_ref().is_some_and(|v| v.connected && v.channel.0 == room) {
                    self.session.streaming = Some((&plugin.folder, feed.id()));
                    self.backend.send(Command::Stream(Some(feed)));
                }
            }
            Action::Stream(stream::Action::End(id)) => {
                if self.session.streaming == Some((&plugin.folder, id)) {
                    self.stop_streaming();
                }
            }
        }
    }

    fn close_page(&mut self, folder: &str) {
        if matches!(&self.center, Center::Page(by, _) if *by == folder) {
            self.center = Center::Content;
        }
    }

    fn sound_action(&mut self, plugin: &'static Plugin, action: sound::Action, cx: &mut Cx) {
        let own = |node: &str| Extension::find(node).is_some_and(|e| e.plugin == Some(&plugin.folder));
        match action {
            sound::Action::Offer(kinds) => {
                let create = move |kind, source| nodes::create(plugin, kind, source);
                if let Err(e) = sleep_media_audio::add_nodes(&plugin.folder, kinds, create) {
                    return self.notify(format!("Узлы плагина «{}» не добавлены: {e}", plugin.folder), cx);
                }
                // Those without an input are wired up when they are seen for the first time.
                let before = self.settings.sound.clone();
                self.settings.sound.complete();
                if self.settings.sound != before {
                    self.settings.save();
                }
                // Those that are in the graph already can run now.
                self.backend.send(Command::Configure(Box::new(self.settings.clone())));
            }
            sound::Action::Configure { node, param, value } => {
                if own(&node) {
                    let all = self.settings.sound.nodes.iter().filter(|s| s.kind() == node);
                    let all: Vec<_> = all.map(|s| s.id.clone()).collect();
                    all.iter().for_each(|id| self.set_value(id, &param, value));
                }
            }
            sound::Action::Message { node, message } => {
                if own(&node) {
                    self.backend.send(Command::Message { node, message });
                }
            }
        }
    }

    fn ui_action(&mut self, folder: &'static str, action: ui::Action, cx: &mut Cx) {
        match action {
            // Has never left its thread.
            ui::Action::Redraw => {}
            ui::Action::Notify(text) => self.notify(text, cx),
            ui::Action::Open(page) => {
                if self.stage == Stage::Main {
                    self.center = Center::Page(folder, page);
                }
            }
            ui::Action::Close => self.close_page(folder),
            ui::Action::ChooseFiles { id, prompt } => {
                let chosen = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: true,
                    prompt: Some(prompt.into()),
                });
                cx.spawn(async move |this, cx| {
                    if let Ok(Ok(Some(files))) = chosen.await {
                        let _ = this.update(cx, |this, _| {
                            if let Some(host) = this.host(folder) {
                                host.input(&id, Input::Files(files));
                            }
                        });
                    }
                })
                .detach();
            }
        }
    }

    /// Tells every plugin what the user sees, if that has changed.
    fn tell_plugins(&mut self) {
        if self.plugin_ui.running.is_empty() {
            return;
        }
        let everything = self.what_plugins_know();
        let mut all = std::mem::take(&mut self.plugin_ui.running);
        for Running { plugin, host, .. } in &mut all {
            let page = match &self.center {
                Center::Page(by, id) if *by == plugin.folder => Some(id.clone()),
                _ => None,
            };
            let streaming = self.session.streaming.is_some_and(|(by, _)| by == plugin.folder);
            let nodes = self.own_nodes(&plugin.folder);
            host.tell(state::State { page, streaming, nodes, ..everything.clone() });
        }
        self.plugin_ui.running = all;
    }

    fn own_nodes(&self, folder: &str) -> Vec<state::Node> {
        let mut nodes = vec![];
        for slot in &self.settings.sound.nodes {
            let extension = self.settings.usable(slot.kind()).filter(|e| e.plugin == Some(folder));
            let Some(extension) = extension else { continue };
            let ids = extension.params.iter().map(|p| p.id.to_owned());
            let values = ids.zip(extension.values(&slot.values)).collect();
            nodes.push(state::Node { id: slot.kind().to_owned(), on: slot.on, values });
        }
        nodes
    }

    fn what_plugins_know(&mut self) -> state::State {
        if self.stage != Stage::Main {
            self.plugin_ui.messages = None;
            return state::State::default();
        }
        let model = &self.model;
        let messages = self
            .plugin_ui
            .messages
            .get_or_insert_with(|| {
                self.session
                    .selected
                    .and_then(|c| model.histories.get(&c))
                    .into_iter()
                    .flat_map(|h| &h.messages)
                    .map(|m| state::Message { id: m.id.0, author: m.author_id.0, text: m.content.clone() })
                    .collect()
            })
            .clone();
        let channels = |kind: ChannelKind| {
            let channels = model.channels.iter().filter(move |c| c.kind == kind);
            channels.map(|c| state::Channel { id: c.id.0, name: c.name.clone() }).collect()
        };
        let person = |user: &sleep_protocol::User| state::Person {
            id: user.id.0,
            name: user.display_name.clone(),
            online: model.online.contains(&user.id),
            voice: model.voice.get(&user.id).map(|v| state::Voice {
                room: v.channel_id.0,
                speaking: model.speaking.contains(&user.id),
                muted: v.muted,
                deafened: v.deafened,
                sharing: v.sharing,
            }),
        };
        state::State {
            me: model.me.map(|u| u.0),
            people: model.members().into_iter().map(person).collect(),
            rooms: channels(ChannelKind::Voice),
            topics: channels(ChannelKind::Text),
            room: self.session.voice.as_ref().map(|v| v.channel.0),
            connected: self.session.voice.as_ref().is_some_and(|v| v.connected),
            muted: self.muted,
            deafened: self.deafened,
            topic: self.session.selected.map(|c| c.0),
            messages,
            watching: self.watched().map(|u| u.0),
            page: None,
            streaming: false,
            nodes: vec![],
        }
    }

    // ---- what the user does ----

    pub fn view_input(&mut self, owner: &Owner, id: &str, input: Input) {
        match owner {
            Owner::Plugin(folder) => {
                if let Some(host) = self.host(folder) {
                    host.input(id, input);
                }
            }
            Owner::Node(node) => {
                if let Input::Value(value) = input {
                    self.set_value(node, id, value);
                }
            }
        }
    }

    // ---- what is kept between two pictures ----

    /// Everything of plugins that is or could be shown now.
    pub fn plugin_views(&self) -> Vec<(Owner, Rc<View>)> {
        let plugins = self.plugin_ui.running.iter().flat_map(|Running { plugin, host, .. }| {
            let owner = Owner::Plugin(&plugin.folder);
            host.views().map(move |view| (owner.clone(), view.clone()))
        });
        plugins.collect()
    }

    /// Before anything is drawn.
    pub fn prepare_plugins(&mut self, window: &mut Window, cx: &mut Cx) {
        self.tell_plugins();
        self.plugin_ui.running.iter_mut().for_each(|r| r.host.drawn());
        if !std::mem::take(&mut self.plugin_ui.stale) {
            return;
        }
        let views = self.plugin_views();
        let mut old_widgets = std::mem::take(&mut self.plugin_ui.widgets);
        let mut old_pictures = std::mem::take(&mut self.plugin_ui.pictures);
        for (owner, view) in &views {
            view.walk(&mut |view| {
                if let What::Image(Image::Pixels { width, height, data }) = &view.what {
                    let known = old_pictures.remove(&data.as_ptr());
                    let picture = known.or_else(|| Some((data.clone(), texture(*width, *height, data)?)));
                    self.plugin_ui.pictures.extend(picture.map(|p| (data.as_ptr(), p)));
                }
                let Some(id) = &view.id else { return };
                let id = (owner.clone(), id.clone());
                if self.plugin_ui.widgets.contains_key(&id) {
                    return;
                }
                let known = old_widgets.remove(&id);
                if let Some(widget) = widget(known, &id, &view.what, window, cx) {
                    self.plugin_ui.widgets.insert(id, widget);
                }
            });
        }
        for (_, picture) in old_pictures.into_values() {
            cx.drop_image(picture, None);
        }
    }

    /// The user has changed a field or a slider.
    fn widget_input(&mut self, id: &WidgetId, input: Input) {
        let news = match (self.plugin_ui.widgets.get_mut(id), &input) {
            (Some(Widget::Field { echo, .. }), Input::Text(text)) => echo.send(text.clone()),
            (Some(Widget::Slider { echo, .. }), Input::Value(value)) => echo.send(*value),
            _ => true,
        };
        if news {
            self.view_input(&id.0, &id.1, input);
        }
    }

    // ---- drawing ----

    pub fn has_parts(&self, region: &Region) -> bool {
        !self.plugin_ui.parts.at(region).is_empty()
    }

    /// What plugins put before the content of a region, and after or over it. The
    /// element with that content has to be `relative`.
    pub fn around(&self, region: &Region, cx: &mut Cx) -> [Vec<AnyElement>; 2] {
        let parts = self.plugin_ui.parts.at(region);
        if parts.is_empty() {
            return [vec![], vec![]];
        }
        let place = format!("{region:?}");
        let mut on = |sides: &[Side]| -> Vec<_> {
            let of = |side: &Side| parts.iter().filter(|p| p.side == *side).collect::<Vec<_>>();
            sides.iter().flat_map(of).map(|p| self.beside(&place, p, cx)).collect()
        };
        [on(&[Side::Before]), on(&[Side::After, Side::Over])]
    }

    fn beside(&self, place: &str, part: &Beside, cx: &mut Cx) -> AnyElement {
        let Beside { plugin, number, side, view } = part;
        let path = format!("{plugin}-{place}-{number}");
        let drawn = self.draw(Owner::Plugin(plugin), &path, view, false, cx);
        if *side == Side::Over {
            return div().absolute().inset_0().child(drawn).into_any_element();
        }
        let mut reacts = false;
        view.walk(&mut |v| reacts |= v.id.is_some());
        div()
            .when(view.style.grow, |d| d.flex_1().min_w_0())
            .when(!view.style.grow, |d| d.flex_none().max_w_full())
            // The region itself may do something else.
            .when(reacts, |d| d.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()))
            .child(drawn)
            .into_any_element()
    }

    /// What plugins show above the whole window.
    pub fn above_window(&self, cx: &mut Cx) -> Vec<AnyElement> {
        self.plugin_ui.parts.window.iter().map(|p| self.beside("window", p, cx)).collect()
    }

    pub fn page_view(&self, folder: &'static str, page: &str, cx: &mut Cx) -> AnyElement {
        let shown = self.host(folder).and_then(|h| h.page(page));
        let body = match shown {
            Some((_, view)) => self.draw(Owner::Plugin(folder), &format!("{folder}-page-{page}"), view, false, cx),
            None => sleep_ui::empty("", "Загрузка…").into_any_element(),
        };
        let title = shown.map_or(folder, |(title, _)| title).to_owned();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.header(title, Some(self.close_button(cx))))
            .child(div().flex_1().min_h_0().flex().flex_col().child(body))
            .into_any_element()
    }

    /// `path` is different for everything that is drawn. In a stack nothing gets lower
    /// than it wants to be.
    pub fn draw(&self, owner: Owner, path: &str, view: &View, stacked: bool, cx: &mut Cx) -> AnyElement {
        let style = &view.style;
        let base = styled(div().id(SharedString::from(path.to_owned())), style, stacked);
        let base = base.when_some(view.tooltip.clone().filter(|_| !is_button(view)), |d, text| {
            d.tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
        });
        let id = view.id.clone().unwrap_or_default();
        let all = |stacked, cx: &mut Cx| -> Vec<_> {
            let children = view.children().iter().enumerate();
            children.map(|(i, child)| self.draw(owner.clone(), &format!("{path}.{i}"), child, stacked, cx)).collect()
        };
        // An element that has no size of its own fills the one it is given.
        let wide = style.width.is_some() || style.grow;
        let inner = SharedString::from(format!("{path}.inner"));
        let widget = self.plugin_ui.widgets.get(&(owner.clone(), id.clone()));
        let element = match &view.what {
            What::Row(_) => base.flex().children(all(false, cx)),
            What::Column(_) => base.flex().flex_col().children(all(true, cx)),
            What::Wrap(_) => base.flex().flex_wrap().content_start().children(all(false, cx)),
            What::Layers(children) => {
                let base = if style.at.is_some() { base } else { base.relative() };
                // The first one decides about the size.
                let layers = all(false, cx).into_iter().zip(children).enumerate();
                base.children(layers.map(|(i, (layer, child))| {
                    let place = div().when(i > 0, |d| d.absolute().inset_0());
                    if child.style.at.is_some() { layer } else { place.child(layer).into_any_element() }
                }))
            }
            What::Text(text) => base.child(text.clone()),
            What::Icon(name) => base.child(icon(name).size(px(style.text_size.unwrap_or(16.0)))),
            What::Image(image) => {
                let sized = |i: gpui::Img| {
                    i.object_fit(gpui::ObjectFit::Contain)
                        .when(wide, |i| i.w_full())
                        .when(style.height.is_some(), |i| i.h_full())
                        // Or the picture's own proportions win over the size of the element.
                        .when_some(style.width.zip(style.height), |i, (w, h)| i.aspect_ratio(w / h))
                };
                match image {
                    Image::File(path) => base.child(sized(img(path.clone()))),
                    Image::Pixels { data, .. } => {
                        let known = self.plugin_ui.pictures.get(&data.as_ptr());
                        base.children(known.map(|(_, picture)| sized(img(picture.clone()))))
                    }
                }
            }
            What::Button { label, icon: symbol, look, small, chosen, enabled } => {
                let button = Button::new(inner)
                    .when(*small, |b| b.small())
                    .when(wide, |b| b.w_full())
                    .when(!label.is_empty(), |b| b.label(label.clone()))
                    .when_some(symbol.as_ref(), |b, name| b.icon(icon(name)))
                    .when_some(view.tooltip.clone(), |b, text| b.tooltip(text.clone()).accessibility_label(text))
                    .disabled(!enabled)
                    .selected(*chosen);
                let button = match look {
                    Look::Outline => super::view::opens(button.outline(), *chosen),
                    Look::Plain => super::view::opens(button.ghost(), *chosen),
                    Look::Primary => button.primary(),
                    Look::Danger => button.danger(),
                };
                return base.child(button.on_click(click(owner, id, cx))).into_any_element();
            }
            What::Control { value, control } => {
                return base.child(self.control(owner, inner, id, *value, *control, cx)).into_any_element();
            }
            What::Slider { enabled, .. } => {
                return base
                    .when(!wide, |d| d.w(px(120.0)))
                    .children(match widget {
                        Some(Widget::Slider { state, .. }) => {
                            Some(Slider::new(state).bg(color::moon()).text_color(color::text()).disabled(!enabled))
                        }
                        _ => None,
                    })
                    .into_any_element();
            }
            What::Field { .. } => {
                return base
                    .when(!wide, |d| d.w(px(180.0)))
                    .children(match widget {
                        Some(Widget::Field { state, .. }) => Some(InputField::new(state)),
                        _ => None,
                    })
                    .into_any_element();
            }
            What::Canvas { size, shapes } => {
                return base
                    .when(!wide, |d| d.w(px(size.0)).flex_none())
                    .when(style.height.is_none() && !style.grow, |d| d.h(px(size.1)))
                    .child(painting(owner, view.id.clone(), *size, shapes.clone(), cx))
                    .into_any_element();
            }
        };
        if view.id.is_none() {
            return element.into_any_element();
        }
        element.cursor_pointer().hover(|s| s.bg(color::raised())).on_click(click(owner, id, cx)).into_any_element()
    }

    fn control(
        &self,
        owner: Owner,
        path: SharedString,
        id: String,
        value: f32,
        control: Control,
        cx: &mut Cx,
    ) -> AnyElement {
        let (min, max, step, unit) = match control {
            Control::Switch => {
                let switch = Switch::new(path).small().checked(value != 0.0);
                return switch
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        this.view_input(&owner, &id, Input::Value(f32::from(*on)));
                        cx.notify();
                    }))
                    .into_any_element();
            }
            Control::Range { min, max, step, unit } => (min, max, step, unit),
        };
        let button = |name, label, to: f32, usable| {
            let owner = owner.clone();
            let id = id.clone();
            Button::new(SharedString::from(format!("{path}-{name}")))
                .xsmall()
                .outline()
                .label(label)
                .disabled(!usable)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.view_input(&owner, &id, Input::Value(to.max(min).min(max)));
                    cx.notify();
                }))
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(button("less", "−", value - step, value > min))
            .child(div().w(px(56.0)).text_center().child(format!("{value:.0} {unit}")))
            .child(button("more", "+", value + step, value < max))
            .into_any_element()
    }
}

fn is_button(view: &View) -> bool {
    matches!(view.what, What::Button { .. })
}

fn click(
    owner: Owner,
    id: String,
    cx: &mut Cx,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + use<> + 'static {
    let app = cx.entity().downgrade();
    move |_, _, cx| {
        // Not for whatever it is in.
        cx.stop_propagation();
        let _ = app.update(cx, |this, cx| {
            this.view_input(&owner, &id, Input::Click);
            cx.notify();
        });
    }
}

fn texture(width: u32, height: u32, data: &[u8]) -> Option<Arc<gpui::RenderImage>> {
    let buffer = image::RgbaImage::from_raw(width, height, data.to_vec())?;
    Some(Arc::new(gpui::RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// What the element needs to keep, if it does. `known` is what it has kept so far.
fn widget(known: Option<Widget>, id: &WidgetId, what: &What, window: &mut Window, cx: &mut Cx) -> Option<Widget> {
    match (what, known) {
        (What::Field { text, .. }, Some(Widget::Field { state, mut echo, _changed })) => {
            if echo.says(text) {
                state.update(cx, |s, cx| s.set_value(text.clone(), window, cx));
            }
            Some(Widget::Field { state, echo, _changed })
        }
        (What::Field { text, placeholder }, _) => {
            let (id, placeholder) = (id.clone(), placeholder.clone());
            let state = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(text.clone()));
            let changed = cx.subscribe(&state, move |this, state, event, cx| {
                let text = state.read(cx).value().to_string();
                match event {
                    InputEvent::Change => this.widget_input(&id, Input::Text(text)),
                    InputEvent::PressEnter { .. } => this.widget_input(&id, Input::Enter(text)),
                    _ => {}
                }
            });
            Some(Widget::Field { state, echo: Echo::new(text.clone()), _changed: changed })
        }
        (&What::Slider { value, min, max, step, .. }, Some(Widget::Slider { state, mut echo, range, _changed }))
            if range == [min, max, step] =>
        {
            if echo.says(&value) {
                state.update(cx, |s, cx| s.set_value(value, window, cx));
            }
            Some(Widget::Slider { state, echo, range, _changed })
        }
        (&What::Slider { value, min, max, step, .. }, _) => {
            let id = id.clone();
            let state = cx.new(|_| SliderState::new().min(min).max(max).step(step).default_value(value));
            let changed = cx.subscribe(&state, move |this, _, event, cx| {
                if let SliderEvent::Change(to) = event {
                    this.widget_input(&id, Input::Value(to.end()));
                    cx.notify();
                }
            });
            Some(Widget::Slider { state, echo: Echo::new(value), range: [min, max, step], _changed: changed })
        }
        _ => None,
    }
}

fn paint(color: Color) -> gpui::Hsla {
    match color {
        Color::Ground => color::ground(),
        Color::Panel => color::panel(),
        Color::Raised => color::raised(),
        Color::Line => color::line(),
        Color::Text => color::text(),
        Color::Muted => color::muted(),
        Color::Faint => color::faint(),
        Color::Moon => color::moon(),
        Color::Voice => color::voice(),
        Color::Danger => color::danger(),
        Color::Rgba(value) => rgba(value).into(),
    }
}

fn styled(d: Stateful<Div>, style: &Style, stacked: bool) -> Stateful<Div> {
    d.px(px(style.padding.0))
        .py(px(style.padding.1))
        .gap(px(style.gap))
        .rounded(px(style.radius))
        .when(stacked && !style.grow, |d| d.flex_none())
        .when(style.cut, |d| d.min_w_0().truncate())
        .when(style.grow, |d| d.flex_1().min_w_0().min_h_0())
        .when(style.scroll, |d| d.overflow_y_scroll())
        .when(style.bold, |d| d.font_weight(FontWeight::SEMIBOLD))
        .when_some(style.width, |d, to| d.w(px(to)).flex_none())
        .when_some(style.height, |d, to| d.h(px(to)).flex_none())
        .when_some(style.min_height, |d, to| d.min_h(px(to)))
        .when_some(style.max_width, |d, to| d.max_w(px(to)))
        .when_some(style.max_height, |d, to| d.max_h(px(to)))
        .when_some(style.background, |d, to| d.bg(paint(to)))
        .when_some(style.color, |d, to| d.text_color(paint(to)))
        .when_some(style.border, |d, to| d.border_1().border_color(paint(to)))
        .when_some(style.text_size, |d, to| d.text_size(px(to)))
        .when_some(style.opacity, |d, to| d.opacity(to))
        .when_some(style.align, |d, to| match to {
            Align::Start | Align::Between => d.items_start(),
            Align::Center => d.items_center(),
            Align::End => d.items_end(),
        })
        .when_some(style.justify, |d, to| match to {
            Align::Start => d.justify_start(),
            Align::Center => d.justify_center(),
            Align::End => d.justify_end(),
            Align::Between => d.justify_between(),
        })
        .when_some(style.at, |d, (x, y)| {
            let d = d.absolute();
            let d = if x < 0.0 { d.right(px(-x)) } else { d.left(px(x)) };
            if y < 0.0 { d.bottom(px(-y)) } else { d.top(px(y)) }
        })
}

/// How a canvas lies in the window: its shapes keep their proportions.
#[derive(Clone, Copy)]
struct Scale {
    origin: Point<Pixels>,
    factor: f32,
}

impl Scale {
    fn new(bounds: Bounds<Pixels>, (width, height): (f32, f32)) -> Self {
        let room = [f32::from(bounds.size.width), f32::from(bounds.size.height)];
        let factor = (room[0] / width.max(1.0)).min(room[1] / height.max(1.0));
        let shift = point(px((room[0] - width * factor) / 2.0), px((room[1] - height * factor) / 2.0));
        Self { origin: bounds.origin + shift, factor }
    }

    fn there(self, x: f32, y: f32) -> Point<Pixels> {
        self.origin + point(px(x * self.factor), px(y * self.factor))
    }

    fn back(self, at: Point<Pixels>) -> (f32, f32) {
        let from = at - self.origin;
        // Nothing can be pointed at in a canvas without a size.
        let factor = self.factor.max(f32::EPSILON);
        (f32::from(from.x) / factor, f32::from(from.y) / factor)
    }
}

fn painting(
    owner: Owner,
    id: Option<String>,
    extent: (f32, f32),
    shapes: Arc<[Shape]>,
    cx: &mut Cx,
) -> impl IntoElement + use<> {
    let app = cx.entity().downgrade();
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, cx| {
            let scale = Scale::new(bounds, extent);
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                shapes.iter().for_each(|shape| draw_shape(shape, scale, window, cx));
            });
            let Some(id) = id else { return };
            let key = (owner, id);
            // A move that ends where it began is none.
            let last = Rc::new(Cell::new(None));
            let send = move |pointer, at: Point<Pixels>, over: bool, cx: &mut gpui::App| {
                let _ = app.update(cx, |this, cx| {
                    let held = this.plugin_ui.pressed.as_ref() == Some(&key);
                    match pointer {
                        Pointer::Down if over => this.plugin_ui.pressed = Some(key.clone()),
                        Pointer::Move if over || held => {}
                        Pointer::Up if held => this.plugin_ui.pressed = None,
                        _ => return,
                    }
                    if pointer == Pointer::Move && last.replace(Some(at)) == Some(at) {
                        return;
                    }
                    let (x, y) = scale.back(at);
                    this.view_input(&key.0, &key.1, Input::Pointer { pointer, x, y });
                    cx.notify();
                });
            };
            let (down, moved, up) = (send.clone(), send.clone(), send);
            let (over, above) = (hitbox.clone(), hitbox);
            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble && e.button == MouseButton::Left {
                    down(Pointer::Down, e.position, over.is_hovered(window), cx);
                }
            });
            window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                if phase == DispatchPhase::Bubble {
                    moved(Pointer::Move, e.position, above.is_hovered(window), cx);
                }
            });
            window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Bubble && e.button == MouseButton::Left {
                    up(Pointer::Up, e.position, false, cx);
                }
            });
        },
    )
    .size_full()
}

fn draw_shape(shape: &Shape, scale: Scale, window: &mut Window, cx: &mut gpui::App) {
    let length = |l: f32| px(l * scale.factor);
    let path = |mut path: PathBuilder, points: &[(f32, f32)], closed, color, window: &mut Window| {
        let points: Vec<_> = points.iter().map(|(x, y)| scale.there(*x, *y)).collect();
        if points.len() > 1 {
            path.add_polygon(&points, closed);
            // It fails for impossible numbers only.
            if let Ok(path) = path.build() {
                window.paint_path(path, paint(color));
            }
        }
    };
    match shape {
        Shape::Rect { x, y, width, height, radius, color } => {
            let bounds = Bounds::new(scale.there(*x, *y), size(length(*width), length(*height)));
            window.paint_quad(fill(bounds, paint(*color)).corner_radii(length(*radius)));
        }
        Shape::Circle { x, y, radius, color } => {
            let side = length(radius * 2.0);
            let bounds = Bounds::new(scale.there(x - radius, y - radius), size(side, side));
            window.paint_quad(fill(bounds, paint(*color)).corner_radii(length(*radius)));
        }
        Shape::Line { points, width, color } => {
            path(PathBuilder::stroke(length(*width)), points, false, *color, window);
        }
        Shape::Polygon { points, color } => path(PathBuilder::fill(), points, true, *color, window),
        Shape::Text { x, y, size, color, text } => {
            let text = text.replace('\n', " ");
            let mut run = window.text_style().to_run(text.len());
            run.color = paint(*color);
            let line = window.text_system().shape_line(text.into(), length(*size), &[run], None);
            let height = length(size * 1.3);
            if let Err(e) = line.paint(scale.there(*x, *y), height, gpui::TextAlign::Left, None, window, cx) {
                tracing::warn!("text on a canvas: {e:#}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_answer_does_not_undo_what_the_user_types() {
        let mut echo = Echo::new(String::new());
        assert!(echo.send("a".into()) && echo.send("ab".into()) && echo.send("abc".into()));
        assert!(!echo.says(&"ab".into()));
        assert!(!echo.says(&"abc".into()));
        // The plugin empties the field; that is no news to it.
        assert!(echo.says(&String::new()));
        assert!(!echo.send(String::new()));
        // One that never answers cannot disturb.
        assert!(echo.send("x".into()));
        assert!(!echo.says(&String::new()));
    }

    #[test]
    fn a_canvas_is_scaled_in_the_middle_of_its_room() {
        let scale = Scale::new(Bounds::new(point(px(10.0), px(20.0)), size(px(300.0), px(100.0))), (50.0, 50.0));
        assert_eq!(scale.there(0.0, 0.0), point(px(110.0), px(20.0)));
        assert_eq!(scale.there(50.0, 50.0), point(px(210.0), px(120.0)));
        assert_eq!(scale.back(point(px(160.0), px(70.0))), (25.0, 25.0));
    }
}
