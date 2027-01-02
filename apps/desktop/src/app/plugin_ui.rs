//! Draws what plugins describe as [`View`]s, and passes on what the user does with it. The
//! rest of a plugin's life is up to `sleep-client`.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use gpui::prelude::*;
use gpui::{
    AnyElement, Bounds, ContentMask, DispatchPhase, Div, Entity, FontWeight, HitboxBehavior, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, NativeView, PathBuilder, PathPromptOptions, Pixels, Point,
    ScrollHandle, SharedString, Stateful, Subscription, Task, Window, canvas, div, fill, img, px, rgba, size,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input as InputField, InputEvent, InputState};
use gpui_component::slider::{Slider, SliderEvent, SliderState};
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable, Selectable, Sizable};
use sleep_client::Seen;
use sleep_i18n::t;
use sleep_node_editor::{Card, Change, Kind as EditorKind, Node as EditorNode, NodeEditor, Port, Wire};
use sleep_plugin::events::Listener;
use sleep_plugin::ui::{
    self, Align, Color, Control, GraphChange, GraphPort, GraphWire, Image, Input, Look, Picture, Pictures, Pointer,
    Region, Shape, Side, Style, Surface, View, What, chosen,
};
use sleep_plugin_host::host::{Beside, Parts};
use sleep_protocol::ChannelId;
use sleep_ui::{color, icon};
use tokio::sync::mpsc::unbounded_channel;

use super::{AppView, Center, Stage};
use crate::echo::Echo;
use crate::scale::Scale;

type Cx<'a> = gpui::Context<'a, AppView>;

/// Who gets to know what the user does with a [`View`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Owner {
    /// The plugin with this folder.
    Plugin(&'static str),
}

/// Elements that keep something between two pictures, by the id the plugin gave them.
enum Widget {
    Field { state: Entity<InputState>, echo: Echo<String>, _changed: Subscription },
    Slider { state: Entity<SliderState>, echo: Echo<f32>, range: [f32; 3], _changed: Subscription },
    Graph { scroll: ScrollHandle },
}

type WidgetId = (Owner, String);

/// A surface that is shown, or could be. Fields are dropped in this order: the window lets go
/// of the view before the plugin does.
enum Opened {
    Native {
        view: NativeView,
        _surface: Surface,
    },
    Frames(Frames),
    /// The plugin knows, and it is up to it what to do.
    Failed,
}

/// Pictures of a surface without a view: we draw them.
struct Frames {
    _listener: Listener<Picture>,
    image: Option<Arc<gpui::RenderImage>>,
    _arrived: Task<()>,
    _surface: Surface,
}

/// Everything [`AppView`] keeps for plugins.
#[derive(Default)]
pub struct PluginUi {
    parts: Parts,
    widgets: HashMap<WidgetId, Widget>,
    /// Textures by the address of their pixels, which are kept so that no others get it.
    pictures: HashMap<*const u8, (Arc<[u8]>, Arc<gpui::RenderImage>)>,
    /// By [`Surface::id`].
    surfaces: HashMap<usize, Opened>,
    /// Views have changed, `widgets`, `pictures` and `surfaces` have not yet.
    stale: bool,
    /// The canvas the mouse button went down on.
    pressed: Option<WidgetId>,
}

impl AppView {
    // ---- the plugins ----

    /// What they draw is not the same any more, or some were switched on or off.
    pub fn plugins_changed(&mut self) {
        if let Center::Page(folder, _) = &self.center
            && self.client.plugins.host(folder).is_none()
        {
            self.center = Center::Content;
        }
        let parts = Parts::collect(self.client.plugins.hosts());
        if !parts.same_messages(&self.plugin_ui.parts) {
            self.list.remeasure();
        }
        self.plugin_ui.parts = parts;
        self.plugin_ui.stale = true;
    }

    fn close_page(&mut self, folder: &str) {
        if matches!(&self.center, Center::Page(by, _) if *by == folder) {
            self.center = Center::Content;
        }
    }

    /// The door of plugins to the window. The others lead into the client.
    pub fn ui_action(&mut self, folder: &'static str, action: ui::Action, cx: &mut Cx) {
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
            ui::Action::ShowStage => {
                if self.stage == Stage::Main {
                    self.center = Center::Content;
                }
            }
            ui::Action::Join(room) => {
                // Only the client knows which rooms there are.
                if let Some(room) = self.client.model.channel(ChannelId(room)).map(|c| c.id) {
                    self.join_voice(room);
                }
            }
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
                            if let Some(host) = this.client.plugins.host(folder) {
                                host.input(&id, Input::Files(files));
                            }
                        });
                    }
                })
                .detach();
            }
        }
    }

    // ---- what the user does ----

    pub fn view_input(&mut self, owner: &Owner, id: &str, input: Input) {
        match owner {
            Owner::Plugin(folder) => {
                if let Some(host) = self.client.plugins.host(folder) {
                    host.input(id, input);
                }
            }
        }
    }

    // ---- what is kept between two pictures ----

    /// Everything of plugins that is or could be shown now.
    pub fn plugin_views(&self) -> Vec<(Owner, Arc<View>)> {
        let plugins = self.client.plugins.hosts().flat_map(|(folder, host)| {
            let owner = Owner::Plugin(folder);
            host.views().map(move |view| (owner.clone(), view.clone()))
        });
        plugins.collect()
    }

    /// Before anything is drawn.
    pub fn prepare_plugins(&mut self, window: &mut Window, cx: &mut Cx) {
        let page = match &self.center {
            Center::Page(by, id) => Some((*by, id.clone())),
            _ => None,
        };
        let seen = Seen {
            topic: self.session.selected,
            page,
            stage: self.center == Center::Content,
        };
        self.client.tell_plugins(&seen);
        self.client.plugins.drawn();
        if !std::mem::take(&mut self.plugin_ui.stale) {
            return;
        }
        let views = self.plugin_views();
        let mut old_widgets = std::mem::take(&mut self.plugin_ui.widgets);
        let mut old_pictures = std::mem::take(&mut self.plugin_ui.pictures);
        let mut old_surfaces = std::mem::take(&mut self.plugin_ui.surfaces);
        for (owner, view) in &views {
            view.walk(&mut |view| {
                if let What::Image(Image::Pixels { width, height, data }) = &view.what {
                    let known = old_pictures.remove(&data.as_ptr());
                    let picture = known.or_else(|| Some((data.clone(), texture(*width, *height, data)?)));
                    self.plugin_ui.pictures.extend(picture.map(|p| (data.as_ptr(), p)));
                }
                if let What::Surface(surface) = &view.what {
                    let known = old_surfaces.remove(&surface.id());
                    let surfaces = &mut self.plugin_ui.surfaces;
                    surfaces.entry(surface.id()).or_insert_with(|| known.unwrap_or_else(|| open(surface, window, cx)));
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
        for old in old_surfaces.into_values() {
            if let Opened::Frames(Frames { image: Some(image), .. }) = old {
                cx.drop_image(image, None);
            }
        }
    }

    /// A new picture of this surface.
    fn show_frame(&mut self, surface: usize, Picture { width, height, data }: Picture, cx: &mut Cx) {
        let Some(Opened::Frames(frames)) = self.plugin_ui.surfaces.get_mut(&surface) else { return };
        let Some(buffer) = image::RgbaImage::from_raw(width, height, data) else { return };
        let frame = gpui::RenderImage::new(vec![image::Frame::new(buffer)]);
        if let Some(old) = frames.image.replace(Arc::new(frame)) {
            cx.drop_image(old, None);
        }
        cx.notify();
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

    /// Whether a plugin has something in the middle of the window, and nothing covers it.
    pub fn has_stage(&self) -> bool {
        self.center == Center::Content && self.client.plugins.stage().is_some()
    }

    pub fn stage_view(&self, cx: &mut Cx) -> Option<AnyElement> {
        let (folder, view) = self.client.plugins.stage()?;
        let body = self.draw(Owner::Plugin(folder), &format!("{folder}-stage"), view, false, cx);
        Some(div().size_full().flex().flex_col().child(body).into_any_element())
    }

    pub fn page_view(&self, folder: &'static str, page: &str, cx: &mut Cx) -> AnyElement {
        let shown = self.client.plugins.host(folder).and_then(|h| h.page(page));
        let body = match shown {
            Some((_, view)) => self.draw(Owner::Plugin(folder), &format!("{folder}-page-{page}"), view, false, cx),
            None => sleep_ui::empty("", t("app.loading")).into_any_element(),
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
                // The first one decides about the size, unless they take the room that is left.
                let layers = all(false, cx).into_iter().zip(children).enumerate();
                let grow = style.grow;
                base.children(layers.map(move |(i, (layer, child))| {
                    let place = div().when(i == 0 && grow, |d| d.size_full());
                    let place = place.when(i > 0, |d| d.absolute().inset_0().flex().flex_col());
                    if child.style.at.is_some() { layer } else { place.child(layer).into_any_element() }
                }))
            }
            What::Text(text) => base.child(text.clone()),
            What::Icon(name) => base.child(ui_icon(name).size(px(style.text_size.unwrap_or(16.0)))),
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
            What::Surface(surface) => {
                let shown = match self.plugin_ui.surfaces.get(&surface.id()) {
                    Some(Opened::Native { view, .. }) => Some(view.clone().into_any_element()),
                    Some(Opened::Frames(Frames { image: Some(image), .. })) => {
                        Some(img(image.clone()).object_fit(gpui::ObjectFit::Contain).size_full().into_any_element())
                    }
                    _ => None,
                };
                base.size_full().children(shown)
            }
            What::Button { label, icon: symbol, look, small, chosen, enabled } => {
                let button = Button::new(inner)
                    .when(*small, |b| b.small())
                    .when(wide, |b| b.w_full())
                    .when(!label.is_empty(), |b| b.label(label.clone()))
                    .when_some(symbol.as_ref(), |b, name| b.icon(ui_icon(name)))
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
            What::Graph(graph) => {
                let scroll = match widget {
                    Some(Widget::Graph { scroll }) => scroll,
                    _ => return base.into_any_element(),
                };
                let cards: Vec<_> = graph
                    .cards
                    .iter()
                    .enumerate()
                    .map(|(ci, c)| Card {
                        node: EditorNode {
                            id: c.id.clone().into(),
                            inputs: c.inputs.iter().cloned().map(SharedString::from).collect(),
                            outputs: c.outputs.iter().cloned().map(SharedString::from).collect(),
                        },
                        pinned: c.pinned,
                        title: c.title.clone().into(),
                        faded: c.faded,
                        selected: c.selected,
                        body: c
                            .body
                            .iter()
                            .enumerate()
                            .map(|(bi, v)| self.draw(owner.clone(), &format!("{path}.c{ci}.{bi}"), v, true, cx))
                            .collect(),
                    })
                    .collect();
                let wires = graph.wires.iter().map(|w| {
                    Wire::new(Port::new(&w.from.node, w.from.number), Port::new(&w.to.node, w.to.number))
                });
                let kinds = graph.kinds.iter().map(|k| EditorKind {
                    id: k.id.clone().into(),
                    name: k.name.clone().into(),
                    about: k.about.clone().into(),
                });
                let (owner_cb, id_cb) = (owner.clone(), id.clone());
                let changed = cx.listener(move |this, change: &Change, _, cx| {
                    let wire = |w: &Wire| GraphWire {
                        from: GraphPort { node: w.from.node.clone(), number: w.from.number },
                        to: GraphPort { node: w.to.node.clone(), number: w.to.number },
                    };
                    let change = match change {
                        Change::Connect(w) => GraphChange::Connect(wire(w)),
                        Change::Disconnect(w) => GraphChange::Disconnect(wire(w)),
                        Change::Add { kind, into } => {
                            GraphChange::Add { kind: kind.to_string(), into: into.as_ref().map(wire) }
                        }
                        Change::Put { node, into } => GraphChange::Put { node: node.to_string(), into: wire(into) },
                        Change::Remove(node) => GraphChange::Remove(node.to_string()),
                        Change::Select(node) => GraphChange::Select(node.to_string()),
                    };
                    this.view_input(&owner_cb, &id_cb, Input::Graph(change));
                    cx.notify();
                });
                let editor = NodeEditor::new(inner, scroll, changed).cards(cards).wires(wires).kinds(kinds);
                return base.child(editor).into_any_element();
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
            Control::Range { min, max, step, unit } => (min, max, step, t(unit)),
            Control::Choice { none, names } => {
                let mut options = vec![(t(none), 0.0)];
                options.extend(names().into_iter().map(|name| (chosen(&name), name)).map(|(v, name)| (name, v)));
                if options.iter().all(|(_, v)| *v != value) {
                    options.push((t("app.unavailable"), value));
                }
                let buttons = options.into_iter().enumerate().map(|(i, (name, to))| {
                    let (owner, id) = (owner.clone(), id.clone());
                    let button = Button::new((path.clone(), i)).small().label(name);
                    let button = if to == value { button.primary() } else { button.outline() };
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        this.view_input(&owner, &id, Input::Value(to));
                        cx.notify();
                    }))
                });
                return div().flex().flex_wrap().gap_2().children(buttons).into_any_element();
            }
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

fn ui_icon(source: &str) -> gpui_component::Icon {
    if source.starts_with('<') { gpui_component::Icon::empty().data(source.as_bytes()) } else { icon(source) }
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

/// Puts the plugin's view into the window. Without one, because the plugin or the system has
/// no such thing, we draw the pictures.
fn open(surface: &Surface, window: &mut Window, cx: &mut Cx) -> Opened {
    // Waits until we come to draw it; older ones are dropped.
    let newest = Arc::<Mutex<Option<Picture>>>::default();
    let (wake, mut woken) = unbounded_channel();
    let waiting = newest.clone();
    let listener = Listener::new(move |picture| {
        let old = waiting.lock().unwrap_or_else(PoisonError::into_inner).replace(picture);
        if old.is_none() {
            let _ = wake.send(());
        }
    });
    let pictures = Pictures::new(listener.events());
    match surface.open(true, pictures.clone()) {
        Ok(None) => {}
        // SAFETY: we are on the main thread, and the plugin promises a new view of the system's
        // kind, which exists as long as the surface.
        Ok(Some(view)) => match unsafe { NativeView::new(view, window, cx) } {
            Ok(native) => {
                native.set_background(gpui::black(), cx);
                return Opened::Native { view: native, _surface: surface.clone() };
            }
            Err(e) => {
                tracing::info!("the plugin cannot draw in this window: {e:#}");
                if surface.open(false, pictures).is_err() {
                    return Opened::Failed;
                }
            }
        },
        Err(_) => return Opened::Failed,
    }
    let id = surface.id();
    let arrived = cx.spawn(async move |this, cx| {
        while woken.recv().await.is_some() {
            let picture = newest.lock().unwrap_or_else(PoisonError::into_inner).take();
            let Some(picture) = picture else { continue };
            if this.update(cx, |this, cx| this.show_frame(id, picture, cx)).is_err() {
                return;
            }
        }
    });
    Opened::Frames(Frames { _listener: listener, image: None, _arrived: arrived, _surface: surface.clone() })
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
        (What::Graph(_), Some(Widget::Graph { scroll })) => Some(Widget::Graph { scroll }),
        (What::Graph(_), _) => Some(Widget::Graph { scroll: ScrollHandle::new() }),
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
