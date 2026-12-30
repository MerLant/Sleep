//! The nodes in the sound settings: cards from left to right, with wires between them.
//! Where a card is follows from the wires, so there is nothing to tidy up.

use std::collections::HashMap;

use gpui::prelude::*;
use gpui::{
    AnyElement, Bounds, Context, DragMoveEvent, Empty, FontWeight, Hsla, PathBuilder, Pixels, Point, ScrollHandle,
    SharedString, Window, canvas, div, point, px, relative,
};
use gpui_component::Sizable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::scroll::ScrollableElement;
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use sleep_media_audio::graph::{
    ENDS, Graph, MICROPHONE, PEOPLE, PEOPLE_SOUNDS, Port, SOUNDS, SOURCES, SPEAKERS, Slot, VOICE, Wire,
};
use sleep_media_audio::{Check, Delay, Health, MONO, Meters, NodeMeter, Timing, Track, extensions};
use sleep_plugin::ui::{self, Region};
use sleep_ui::{color, icon_button, section};

use super::plugin_ui::Owner;
use super::view::act;
use super::{AppView, Center, Stage, Tab};
use crate::backend::Command;

type Cx<'a> = Context<'a, AppView>;

const CARD: (f32, f32) = (160.0, 104.0);
/// Between cards, where the wires are, and the names of the ports.
const GAP: (f32, f32) = (80.0, 18.0);
const EDGE: f32 = 12.0;
/// What the pointer has to hit.
const HANDLE: f32 = 22.0;

/// What this page keeps between two pictures.
#[derive(Default)]
pub struct NodesPage {
    pub check: Option<Check>,
    /// What the engine has been told.
    told: (bool, Option<Check>),
    meters: HashMap<Track, Meters>,
    /// Whose settings are open.
    selected: Option<String>,
    pulled: Option<Pulled>,
    pub scroll: ScrollHandle,
    sheet: ScrollHandle,
}

impl NodesPage {
    /// For scripts.
    #[cfg(debug_assertions)]
    pub fn slide(&self, x: f32) {
        self.sheet.set_offset(point(px(-x), px(0.0)));
    }

    /// For scripts: how the page and the nodes are scrolled.
    #[cfg(debug_assertions)]
    pub fn offsets(&self) -> [ScrollHandle; 2] {
        [self.scroll.clone(), self.sheet.clone()]
    }

    pub fn metered(&mut self, meters: Meters) {
        // One that was on its way when the page was closed.
        if self.told.0 {
            self.meters.insert(meters.track, meters);
        }
    }
}

/// The wire that the user is dragging, and where its loose end is in the sheet.
struct Pulled {
    port: Port,
    output: bool,
    at: Point<Pixels>,
}

/// A card on its way to a wire.
struct DraggedNode {
    id: String,
    /// From the list: a kind of node, not one that is there.
    new: bool,
    name: SharedString,
}

/// A wire that is pulled out of a port.
struct DraggedWire {
    port: Port,
    output: bool,
}

impl DraggedWire {
    /// The wire it becomes at a port, unless both are inputs or both outputs.
    fn to(&self, port: &Port, output: bool) -> Option<Wire> {
        match (self.output, output) {
            (true, false) => Some(Wire::new(self.port.clone(), port.clone())),
            (false, true) => Some(Wire::new(port.clone(), self.port.clone())),
            _ => None,
        }
    }
}

/// Follows the pointer.
struct Ghost(SharedString);

impl Render for Ghost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(color::raised())
            .border_1()
            .border_color(color::moon())
            .text_sm()
            .text_color(color::text())
            .child(self.0.clone())
    }
}

// ---- where everything is ----

type Cell = (usize, usize);

/// Columns and lanes of the cards.
#[derive(Debug, Default, PartialEq)]
struct Layout {
    cards: Vec<(String, Cell)>,
    /// The cells every wire goes through between its two cards.
    ways: Vec<(Wire, Vec<Cell>)>,
    size: Cell,
}

/// Sources and ends have lanes of their own: above what concerns the user, below that
/// what concerns the others.
fn own_lane(node: &str) -> Option<usize> {
    let lanes = [(MICROPHONE, 0), (PEOPLE, 2), (PEOPLE_SOUNDS, 3), (VOICE, 0), (SOUNDS, 1), (SPEAKERS, 2)];
    lanes.into_iter().find(|(id, _)| *id == node).map(|(_, lane)| lane)
}

impl Layout {
    fn new(graph: &Graph) -> Self {
        let wired = |id: &str| graph.wires.iter().any(|w| w.touches(id));
        let (used, loose): (Vec<&str>, Vec<&str>) =
            graph.nodes.iter().filter(|s| s.on).map(|s| s.id.as_str()).partition(|id| wired(id));
        let nodes: Vec<&str> = SOURCES.into_iter().chain(used).chain(ENDS).collect();
        // Every node comes after all that it hears. The wires have no circles, so that
        // is settled after as many rounds as there are nodes.
        let mut column: HashMap<&str, usize> = nodes.iter().map(|n| (*n, usize::from(!SOURCES.contains(n)))).collect();
        for _ in &nodes {
            for wire in &graph.wires {
                let (Some(from), Some(to)) =
                    (column.get(wire.from.node.as_str()).copied(), column.get_mut(wire.to.node.as_str()))
                else {
                    continue;
                };
                *to = (*to).max(from + 1);
            }
        }
        let last = column.iter().filter(|(n, _)| !ENDS.contains(n)).map(|(_, c)| c + 1).max().unwrap_or(1);
        column.extend(ENDS.map(|end| (end, last)));
        // One that hears nothing stands right before the first that hears it.
        let inner = nodes.iter().filter(|n| own_lane(n).is_none());
        for node in inner.filter(|n| graph.wires.iter().all(|w| w.to.node != ***n)) {
            let next =
                graph.wires.iter().filter(|w| w.from.node == **node).filter_map(|w| column.get(w.to.node.as_str()));
            if let Some(next) = next.min().copied() {
                column.insert(node, next.saturating_sub(1).max(1));
            }
        }

        let mut lanes: HashMap<&str, usize> = HashMap::new();
        let mut ways: Vec<(Wire, Vec<Cell>)> = graph.wires.iter().map(|w| (w.clone(), vec![])).collect();
        let mut height = 1;
        for c in 0..=last {
            let mut taken: Vec<usize> = vec![];
            let mut take = |wanted: usize| {
                let lane = (wanted..).find(|l| !taken.contains(l)).unwrap_or(wanted);
                taken.push(lane);
                height = height.max(lane + 1);
                lane
            };
            let mut here: Vec<&str> = nodes.iter().copied().filter(|n| column[n] == c).collect();
            // Those with a lane of their own, then those that hear nothing: they stand next
            // to the channel of sounds. The others keep the lane of what they hear.
            let heard = |node: &str, lanes: &HashMap<&str, usize>| {
                let from = graph.wires.iter().filter(|w| w.to.node == node);
                from.filter_map(|w| lanes.get(w.from.node.as_str())).min().copied()
            };
            here.sort_by_key(|n| (own_lane(n).is_none(), heard(n, &lanes)));
            for node in here {
                let wanted = own_lane(node).or_else(|| heard(node, &lanes)).unwrap_or(1);
                let lane = take(wanted);
                lanes.insert(node, lane);
            }
            // Wires that go further must not hide behind the cards.
            for (wire, way) in &mut ways {
                if column[wire.from.node.as_str()] < c && c < column[wire.to.node.as_str()] {
                    let from = way.last().map_or(lanes[wire.from.node.as_str()], |(_, lane)| *lane);
                    way.push((c, take(from)));
                }
            }
        }
        let mut cards: Vec<_> = nodes.iter().map(|n| ((*n).to_owned(), (column[n], lanes[n]))).collect();
        // Those without wires wait below.
        let width = last + 1;
        cards.extend(loose.iter().enumerate().map(|(i, n)| ((*n).to_owned(), (i % width, height + i / width))));
        Self { cards, ways, size: (width, height + loose.len().div_ceil(width)) }
    }

    fn corner((column, lane): Cell) -> (f32, f32) {
        (EDGE + column as f32 * (CARD.0 + GAP.0), EDGE + lane as f32 * (CARD.1 + GAP.1))
    }

    fn extent(&self) -> (f32, f32) {
        let (x, y) = Self::corner(self.size);
        (x - GAP.0 + EDGE, y - GAP.1 + EDGE)
    }

    fn port(&self, port: &Port, output: bool, count: u32) -> Option<(f32, f32)> {
        let (_, cell) = self.cards.iter().find(|(id, _)| *id == port.node)?;
        let (x, y) = Self::corner(*cell);
        Some((if output { x + CARD.0 } else { x }, y + port_height(port.number, count)))
    }

    /// The points a wire goes through: from a card to the gap behind it, and so on.
    fn points(&self, graph: &Graph, wire: &Wire, way: &[Cell]) -> Option<Vec<(f32, f32)>> {
        let mut points = vec![self.port(&wire.from, true, shown_ports(graph, &wire.from.node).1)?];
        for cell in way {
            let (x, y) = Self::corner(*cell);
            points.push((x, y + CARD.1 / 2.0));
            points.push((x + CARD.0, y + CARD.1 / 2.0));
        }
        points.push(self.port(&wire.to, false, shown_ports(graph, &wire.to.node).0)?);
        Some(points)
    }
}

/// Of a node whose plugin is missing, those that are in use.
fn shown_ports(graph: &Graph, id: &str) -> (u32, u32) {
    let known = graph.ports(id);
    if known.0 != u32::MAX {
        return known;
    }
    let used = |port: fn(&Wire) -> &Port| {
        graph.wires.iter().map(port).filter(|p| p.node == id).map(|p| p.number + 1).max().unwrap_or(1)
    };
    (used(|w| &w.to), used(|w| &w.from))
}

fn port_height(number: u32, count: u32) -> f32 {
    CARD.1 * (number + 1) as f32 / (count.max(1) + 1) as f32
}

fn middle(points: &[(f32, f32)]) -> (f32, f32) {
    // In the last gap: wires of one output part before that.
    let [.., a, b] = points else { return (0.0, 0.0) };
    (f32::midpoint(a.0, b.0), f32::midpoint(a.1, b.1))
}

// ---- what the numbers say ----

/// Shortest and longest delay on the ways from a source to an end. `None` if a node on
/// them is not measured, or if there is no way.
fn delays(graph: &Graph, source: &str, end: &str, delay: &dyn Fn(&str) -> Option<f32>) -> Option<(f32, f32)> {
    fn at(graph: &Graph, source: &str, node: &str, delay: &dyn Fn(&str) -> Option<f32>) -> Option<Vec<f32>> {
        if node == source {
            return Some(vec![0.0]);
        }
        let mut all = vec![];
        for wire in graph.wires.iter().filter(|w| w.to.node == node) {
            let before = at(graph, source, &wire.from.node, delay)?;
            // Something that does not come from the source says nothing about delays.
            if before.is_empty() {
                continue;
            }
            let own = if wire.from.node == source { 0.0 } else { delay(&wire.from.node)? };
            all.extend(before.into_iter().map(|b| b + own));
        }
        let shortest = all.iter().copied().reduce(f32::min);
        let longest = all.iter().copied().reduce(f32::max);
        Some(shortest.into_iter().chain(longest).collect())
    }
    let all = at(graph, source, end, delay)?;
    Some((all.iter().copied().reduce(f32::min)?, all.iter().copied().reduce(f32::max)?))
}

/// A node that hears the user and the others runs for both.
fn together(all: impl Iterator<Item = NodeMeter>) -> Option<NodeMeter> {
    let rank = |health| [Health::Running, Health::Loading, Health::Failed].iter().position(|h| *h == health);
    let known = |delay: &Option<Delay>| matches!(delay, Some(Delay::Ms(_)));
    all.reduce(|a, b| NodeMeter {
        id: a.id,
        health: if rank(a.health) >= rank(b.health) { a.health } else { b.health },
        timing: Timing { mean: a.timing.mean + b.timing.mean, peak: a.timing.peak + b.timing.peak },
        input: a.input.max(b.input),
        output: a.output.max(b.output),
        delay: if known(&a.delay) { a.delay } else { b.delay.or(a.delay) },
    })
}

fn number(value: f32) -> String {
    let digits = if value >= 9.95 {
        0
    } else if value >= 0.995 {
        1
    } else {
        2
    };
    format!("{value:.digits$}").replace('.', ",")
}

fn delay_text(delay: Delay) -> String {
    match delay {
        Delay::Measuring => "ждём речь…".into(),
        Delay::Ms(ms) if ms < 1.0 => "без задержки".into(),
        Delay::Ms(ms) => format!("задержка {} мс", ms.round()),
        Delay::Unknown => "задержку не измерить".into(),
    }
}

/// Quiet sounds count as well: -60 dB is empty, 0 dB is full.
fn fullness(peak: f32) -> f32 {
    (1.0 + 20.0 * peak.max(1e-6).log10() / 60.0).clamp(0.0, 1.0)
}

fn level(peak: f32) -> impl IntoElement {
    let tone = if peak > 0.99 { color::danger() } else { color::voice() };
    div()
        .flex_1()
        .h(px(3.0))
        .rounded_full()
        .bg(color::line())
        .child(div().h_full().rounded_full().bg(tone).w(relative(fullness(peak))))
}

fn hint(text: impl Into<SharedString>, tone: Hsla) -> gpui::Div {
    div().text_xs().text_color(tone).child(text.into())
}

impl AppView {
    // ---- what the user does ----

    /// Meters cost a little, so they run only while somebody sees them. A check ends
    /// with the page, or the user would stay unheard without knowing why.
    pub(super) fn look_at_nodes(&mut self, cx: &Cx) {
        if !cx.has_active_drag() {
            self.nodes.pulled = None;
        }
        let seen = self.stage == Stage::Main && self.center == Center::Settings && self.tab == Tab::Sound;
        if !seen {
            self.nodes.check = None;
            self.nodes.meters.clear();
        }
        let wanted = (seen, self.nodes.check);
        if self.nodes.told != wanted {
            self.nodes.told = wanted;
            self.backend.send(Command::Look { metered: seen, check: self.nodes.check });
        }
    }

    /// Without a wire the user has yet to connect it.
    pub(super) fn add_node(&mut self, kind: &str, wire: Option<&Wire>) {
        let graph = &mut self.settings.sound;
        let id = graph.add(kind);
        match wire {
            Some(wire) => graph.put_into(&id, wire),
            None if graph.ports(&id).0 == 0 => graph.bring(&id),
            None => {}
        }
        self.save_settings();
    }

    pub(super) fn select_node(&mut self, id: &str) {
        let open = self.nodes.selected.as_deref() == Some(id);
        self.nodes.selected = (!open).then(|| id.to_owned());
    }

    pub(super) fn connect(&mut self, wire: Wire, cx: &mut Cx) {
        match self.settings.sound.connect(wire) {
            Ok(()) => self.save_settings(),
            Err(e) => self.notify(e.into(), cx),
        }
    }

    pub(super) fn disconnect(&mut self, wire: &Wire) {
        self.settings.sound.disconnect(wire);
        self.save_settings();
    }

    pub(super) fn put_node(&mut self, id: &str, wire: &Wire) {
        self.settings.sound.put_into(id, wire);
        self.save_settings();
    }

    pub(super) fn remove_node(&mut self, id: &str) {
        self.settings.sound.remove(id);
        self.nodes.selected.take_if(|s| s == id);
        self.save_settings();
    }

    pub(super) fn set_value(&mut self, id: &str, param: &str, value: f32) {
        let Some(slot) = self.settings.sound.slot_mut(id) else { return };
        let Some(extension) = slot.extension() else { return };
        let Some(param) = extension.params.iter().find(|p| p.id == param) else { return };
        slot.values.insert(param.id.into(), param.repair(Some(value)));
        self.save_settings();
    }

    // ---- what the user sees ----

    pub(super) fn nodes_group(&self, cx: &mut Cx) -> impl IntoElement + use<> {
        let about = "Потяните за точку на карточке, чтобы провести провод, или перетащите карточку на провод. \
                     Голоса не смешиваются: каждого обрабатывает своя копия нод";
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(section("Путь звука"))
            .child(self.check_row(cx))
            .child(self.sheet(cx))
            .children(self.shelf(cx))
            .child(self.totals())
            .children(self.selected_node(cx))
            .child(hint(about, color::muted()))
    }

    fn check_row(&self, cx: &mut Cx) -> impl IntoElement + use<> {
        let check = self.nodes.check;
        let button = Button::new("check").small();
        let button = match check {
            Some(_) => button.primary().label("Закончить проверку"),
            None => button.outline().label("Проверить на себе"),
        };
        let button = button.on_click(act(cx, move |this, _| {
            this.nodes.check = check.is_none().then_some(Check { as_other: false, hear: true });
        }));
        let toggle = |id: &'static str, label: &'static str, on: bool, set: fn(&mut Check, bool)| {
            Switch::new(id).small().checked(on).label(label).on_click(cx.listener(move |this, on: &bool, _, cx| {
                if let Some(check) = &mut this.nodes.check {
                    set(check, *on);
                }
                cx.notify();
            }))
        };
        let toggles = check.map(|c| {
            [
                toggle("check-hear", "Слышать себя", c.hear, |c, on| c.hear = on),
                toggle("check-other", "Как собеседника", c.as_other, |c, on| c.as_other = on)
                    .tooltip("Провести ваш голос ещё и через ноды собеседников"),
            ]
        });
        let text = match check {
            Some(Check { hear: true, .. }) => {
                "Остальные вас сейчас не слышат. Наденьте наушники, иначе звук пойдёт по кругу"
            }
            Some(_) => "Остальные вас сейчас не слышат",
            None => "Услышите себя так, как вас слышат остальные",
        };
        let tone = if check.is_some() { color::moon() } else { color::muted() };
        let row = div().flex().flex_wrap().items_center().gap_3().child(button);
        row.children(toggles.into_iter().flatten()).child(hint(text, tone))
    }

    /// Kinds of nodes to add. More than one of those that bring sound would play
    /// everything twice.
    fn shelf(&self, cx: &mut Cx) -> Option<AnyElement> {
        let there = |kind: &str| self.settings.sound.nodes.iter().any(|s| s.on && s.kind() == kind);
        let kinds = extensions().into_iter().filter(|e| self.settings.usable(e.id).is_some());
        let chips: Vec<_> = kinds
            .filter(|e| !e.inputs.is_empty() || !there(e.id))
            .map(|extension| {
                let (id, name, about) = (extension.id, SharedString::from(extension.name), extension.about);
                let dragged = DraggedNode { id: id.into(), new: true, name: name.clone() };
                div()
                    .id(SharedString::from(format!("add-{id}")))
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(color::line())
                    .text_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(color::raised()))
                    .child(sleep_ui::icon("plus").size(px(12.0)))
                    .child(name)
                    .tooltip(move |window, cx| Tooltip::new(about).build(window, cx))
                    .on_click(act(cx, move |this, _| this.add_node(id, None)))
                    .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| Ghost(dragged.name.clone())))
            })
            .collect();
        if chips.is_empty() {
            return None;
        }
        let row = div().flex().flex_wrap().items_center().gap_2().child(hint("Добавить", color::muted()));
        Some(row.children(chips).into_any_element())
    }

    fn sheet(&self, cx: &mut Cx) -> impl IntoElement + use<> {
        let graph = &self.settings.sound;
        let layout = Layout::new(graph);
        let (width, height) = layout.extent();
        let lines: Vec<_> = layout
            .ways
            .iter()
            .filter_map(|(wire, way)| Some((wire.clone(), layout.points(graph, wire, way)?)))
            .collect();
        let cards: Vec<_> = layout.cards.iter().map(|(id, cell)| self.card(id, *cell, cx)).collect();
        let handles: Vec<_> =
            lines.iter().enumerate().map(|(i, (wire, points))| wire_handle(i, wire, middle(points), cx)).collect();
        let pulled = self.nodes.pulled.as_ref().and_then(|p| {
            let (inputs, outputs) = shown_ports(graph, &p.port.node);
            let (x, y) = layout.port(&p.port, p.output, if p.output { outputs } else { inputs })?;
            let start = point(px(x), px(y));
            Some(if p.output { [start, p.at] } else { [p.at, start] })
        });
        let sheet = div()
            .id("sheet")
            .relative()
            .flex_none()
            .w(px(width))
            .h(px(height))
            .on_drag_move(cx.listener(move |this, e: &DragMoveEvent<DraggedWire>, _, cx| {
                let DraggedWire { port, output } = e.drag(cx);
                let at = e.event.position - e.bounds.origin;
                this.nodes.pulled = Some(Pulled { port: port.clone(), output: *output, at });
                cx.notify();
            }))
            .child(wires(lines, pulled))
            .children(cards)
            .children(handles);
        div()
            .rounded_md()
            .bg(color::panel())
            // Beside the wires.
            .on_drop(cx.listener(|this, dragged: &DraggedNode, _, cx| {
                if dragged.new {
                    this.add_node(&dragged.id, None);
                    cx.notify();
                }
            }))
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("sheet-scroll")
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&self.nodes.sheet)
                            .child(sheet),
                    )
                    .horizontal_scrollbar(&self.nodes.sheet),
            )
    }

    fn meter(&self, id: &str) -> Option<NodeMeter> {
        together(self.nodes.meters.values().flat_map(|m| &m.nodes).filter(|n| &*n.id == id).cloned())
    }

    fn card(&self, id: &str, cell: Cell, cx: &mut Cx) -> AnyElement {
        let graph = &self.settings.sound;
        let end = own_lane(id).is_some();
        let kind = graph.slot(id).map_or(id, Slot::kind);
        let extension = self.settings.usable(kind);
        let name: SharedString = match id {
            MICROPHONE => "Микрофон".into(),
            PEOPLE => "Собеседники".into(),
            PEOPLE_SOUNDS => "Звуки собеседников".into(),
            VOICE => "Канал голоса".into(),
            SOUNDS => "Канал звуков".into(),
            SPEAKERS => "Динамики".into(),
            _ => extension.map_or_else(|| kind.to_owned().into(), |e| e.name.into()),
        };
        let on = end || extension.is_some();
        let chosen = self.nodes.selected.as_deref() == Some(id);
        let body = if end { self.end_body(id, cx) } else { self.node_body(id) };
        let node = id.to_owned();
        let remove = (!end).then(|| {
            let node = node.clone();
            // The card itself is clicked and dragged, too.
            div().on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(
                icon_button(SharedString::from(format!("remove-{id}")), "x", "Убрать из схемы")
                    .xsmall()
                    .on_click(act(cx, move |this, _| this.remove_node(&node))),
            )
        });
        let card = div()
            .id(SharedString::from(format!("card-{id}")))
            .w(px(CARD.0))
            .h(px(CARD.1))
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(color::raised())
            .border_1()
            .border_color(if chosen { color::moon() } else { color::line() })
            .drag_over::<DraggedWire>(|style, _, _, _| style.border_color(color::moon()))
            .on_drop(cx.listener({
                let node = node.clone();
                move |this, dragged: &DraggedWire, _, cx| {
                    if let Some(wire) = dragged.to(&Port::new(&node, 0), !dragged.output) {
                        this.connect(wire, cx);
                        cx.notify();
                    }
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if on { color::text() } else { color::muted() })
                            .child(name.clone()),
                    )
                    .children(remove),
            )
            .children(body)
            .when(!end, |d| {
                let dragged = DraggedNode { id: node.clone(), new: false, name };
                d.cursor_pointer()
                    .on_click(act(cx, move |this, _| this.select_node(&node)))
                    .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| Ghost(dragged.name.clone())))
            });
        let (inputs, outputs) = shown_ports(graph, id);
        let sides = [(inputs, false), (outputs, true)];
        let dots: Vec<_> = sides
            .into_iter()
            .flat_map(|(count, output)| (0..count).map(move |number| (number, count, output)))
            .flat_map(|(number, count, output)| {
                let names = match extension {
                    Some(e) if !end => {
                        if output {
                            e.outputs
                        } else {
                            e.inputs
                        }
                    }
                    // Nobody knows them if the plugin is missing.
                    _ => {
                        if end {
                            MONO
                        } else {
                            &[]
                        }
                    }
                };
                let name = names.get(number as usize).copied().unwrap_or("?");
                [port_name(name, number, count, output), port_dot(Port::new(id, number), name, count, output, cx)]
            })
            .collect();
        let (x, y) = Layout::corner(cell);
        let place = div().absolute().left(px(x)).top(px(y)).w(px(CARD.0)).h(px(CARD.1));
        place.child(card).children(dots).into_any_element()
    }

    fn end_body(&self, id: &str, cx: &mut Cx) -> Vec<AnyElement> {
        let loud = self.nodes.meters.values().filter_map(|m| m.levels.get(id)).copied().fold(0.0, f32::max);
        let level = div().flex().py_1().child(level(loud)).into_any_element();
        let below = match id {
            VOICE => Switch::new("only-speech")
                .small()
                .checked(self.settings.only_speech)
                .label("Только речь")
                .tooltip("Передаёт голос, пока вы говорите. Без этого микрофон открыт всегда")
                .on_click(cx.listener(|this, on: &bool, _, cx| {
                    this.settings.only_speech = *on;
                    this.save_settings();
                    cx.notify();
                }))
                .into_any_element(),
            SOUNDS => hint("Громкость каждый выбирает сам", color::muted()).into_any_element(),
            PEOPLE => hint("Каждый отдельно", color::muted()).into_any_element(),
            PEOPLE_SOUNDS => hint("Их саундпады", color::muted()).into_any_element(),
            _ => return vec![level],
        };
        vec![level, below]
    }

    fn node_body(&self, id: &str) -> Vec<AnyElement> {
        let text = |text: &str, tone| vec![hint(text.to_owned(), tone).into_any_element()];
        let graph = &self.settings.sound;
        if !graph.slot(id).is_some_and(|s| self.settings.usable(s.kind()).is_some()) {
            return text("Плагин выключен или удалён, звук проходит мимо", color::muted());
        }
        if !graph.wires.iter().any(|w| w.touches(id)) {
            return text("Не подключено. Перетащите на провод", color::moon());
        }
        let Some(meter) = self.meter(id) else { return vec![] };
        match meter.health {
            Health::Loading => return text("Загружается…", color::muted()),
            Health::Failed => return text("Отключилось из-за ошибки, звук проходит мимо", color::danger()),
            Health::Running => {}
        }
        let timing = format!("{} мс, пик {}", number(meter.timing.mean), number(meter.timing.peak));
        // Of the 10 ms that all nodes have together.
        let tone = if meter.timing.peak > 5.0 { color::danger() } else { color::muted() };
        let levels = div().flex().gap_1().pt_1().child(level(meter.input)).child(level(meter.output));
        let delay = meter.delay.map(|d| hint(delay_text(d), color::muted()).truncate().into_any_element());
        std::iter::once(hint(timing, tone).truncate().into_any_element())
            .chain(delay)
            .chain([levels.into_any_element()])
            .collect()
    }

    fn totals(&self) -> AnyElement {
        let graph = self.settings.running();
        let delay = |id: &str| match self.meter(id) {
            Some(NodeMeter { health: Health::Running, delay: Some(Delay::Ms(ms)), .. }) => Some(ms),
            Some(NodeMeter { health: Health::Running, delay: Some(_), .. }) => None,
            _ => Some(0.0),
        };
        let mut lines = vec![];
        for (track, name, end) in
            [(Track::Microphone, "Ваш голос", VOICE), (Track::Voices, "Голоса собеседников", SPEAKERS)]
        {
            // Until something has gone through the nodes there is nothing to tell.
            let Some(meters) = self.nodes.meters.get(&track).filter(|m| m.total.peak > 0.0) else { continue };
            let delays = delays(&graph, track.source(), end, &delay);
            let late = match delays {
                Some((_, longest)) => format!("задержка {} мс", longest.round()),
                None if graph.reaches(track.source(), end) => "задержка пока не известна".into(),
                None => "никуда не подключено".into(),
            };
            let text = format!(
                "{name}: обработка {} мс из 10, пик {}, из них поиск речи {} · {late}",
                number(meters.total.mean),
                number(meters.total.peak),
                number(meters.detector.mean),
            );
            lines.push(hint(text, color::muted()));
            if let Some((shortest, longest)) = delays.filter(|(shortest, longest)| longest - shortest > 1.0) {
                let text = format!(
                    "{name}: разные пути расходятся на {} мс, может звучать гулко",
                    (longest - shortest).round()
                );
                lines.push(hint(text, color::moon()));
            }
        }
        if lines.is_empty() {
            lines.push(hint("Цифры появятся в комнате или когда вы начнёте проверку", color::muted()));
        }
        div().flex().flex_col().gap_1().children(lines).into_any_element()
    }

    /// The settings of the chosen node, and what its plugin draws there.
    fn selected_node(&self, cx: &mut Cx) -> Option<AnyElement> {
        let slot = self.settings.sound.slot(self.nodes.selected.as_ref()?).filter(|s| s.on)?;
        let extension = self.settings.usable(slot.kind())?;
        let [before, after] = self.around(&Region::Node(extension.id.into()), cx);
        let params = (!extension.params.is_empty()).then(|| {
            let values = extension.values(&slot.values);
            let view = ui::column(extension.params.iter().zip(values).map(|(p, value)| ui::param(p, value)));
            self.draw(Owner::node(&slot.id), &format!("params-{}", slot.id), &view, true, cx)
        });
        let nothing = (params.is_none() && before.is_empty() && after.is_empty())
            .then(|| hint("Настраивать здесь нечего", color::muted()));
        let card = div()
            .relative()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(color::raised())
            .child(div().child(extension.name).child(hint(extension.about, color::muted())))
            .children(before)
            .children(params)
            .children(nothing)
            .children(after);
        Some(card.into_any_element())
    }
}

/// Beside the card, above the wire.
fn port_name(name: &'static str, number: u32, count: u32, output: bool) -> AnyElement {
    let width = GAP.0 / 2.0 - 11.0;
    let label = div().absolute().top(px(port_height(number, count) - 18.0)).w(px(width)).truncate();
    let label = if output { label.left(px(CARD.0 + 5.0)) } else { label.left(px(-5.0 - width)).text_right() };
    label.text_size(px(9.0)).text_color(color::muted()).child(name).into_any_element()
}

fn port_dot(port: Port, name: &str, count: u32, output: bool, cx: &mut Cx) -> AnyElement {
    let y = port_height(port.number, count) - HANDLE / 2.0;
    let x = if output { CARD.0 } else { 0.0 } - HANDLE / 2.0;
    let name = SharedString::from(format!("{}: {name}", if output { "Выход" } else { "Вход" }));
    let dragged = DraggedWire { port: port.clone(), output };
    div()
        .id(SharedString::from(format!("port-{}-{}-{output}", port.node, port.number)))
        .absolute()
        .left(px(x))
        .top(px(y))
        .size(px(HANDLE))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .cursor_pointer()
        .block_mouse_except_scroll()
        .hover(|s| s.bg(color::moon().opacity(0.25)))
        .drag_over::<DraggedWire>(|style, _, _, _| style.bg(color::moon().opacity(0.4)))
        .tooltip(move |window, cx| Tooltip::new(name.clone()).build(window, cx))
        .on_drag(dragged, |_, _, _, cx| cx.new(|_| Empty))
        .on_drop(cx.listener(move |this, dragged: &DraggedWire, _, cx| {
            if let Some(wire) = dragged.to(&port, output) {
                this.connect(wire, cx);
                cx.notify();
            }
        }))
        .child(div().size(px(9.0)).rounded_full().bg(color::muted()).border_1().border_color(color::panel()))
        .into_any_element()
}

/// Takes a wire away, or a node in.
fn wire_handle(number: usize, wire: &Wire, (x, y): (f32, f32), cx: &mut Cx) -> AnyElement {
    let (gone, target) = (wire.clone(), wire.clone());
    let name = SharedString::from(format!("wire-{number}"));
    div()
        .id(name.clone())
        .group(name.clone())
        .absolute()
        .left(px(x - HANDLE / 2.0))
        .top(px(y - HANDLE / 2.0))
        .size(px(HANDLE))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .cursor_pointer()
        .block_mouse_except_scroll()
        .drag_over::<DraggedNode>(|style, _, _, _| style.bg(color::moon()))
        .tooltip(|window, cx| Tooltip::new("Отсоединить").build(window, cx))
        .on_click(act(cx, move |this, _| this.disconnect(&gone)))
        .on_drop(cx.listener(move |this, dragged: &DraggedNode, _, cx| {
            if dragged.new {
                this.add_node(&dragged.id, Some(&target));
            } else {
                this.put_node(&dragged.id, &target);
            }
            cx.notify();
        }))
        .child(
            div()
                .size(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(color::line())
                .text_color(color::muted())
                .group_hover(name, |s| s.bg(color::danger()).text_color(color::panel()))
                .child(sleep_ui::icon("x").size(px(10.0))),
        )
        .into_any_element()
}

/// Lies below the cards.
fn wires(lines: Vec<(Wire, Vec<(f32, f32)>)>, pulled: Option<[Point<Pixels>; 2]>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds: Bounds<Pixels>, (), window, _| {
            let there = |(x, y): (f32, f32)| bounds.origin + point(px(x), px(y));
            let mut curve = |points: &[Point<Pixels>], tone: Hsla| {
                let mut path = PathBuilder::stroke(px(2.0));
                path.move_to(points[0]);
                for (i, pair) in points.windows(2).enumerate() {
                    let [a, b] = [pair[0], pair[1]];
                    if i % 2 == 0 {
                        let bend = px(f32::from(b.x - a.x).abs().max(24.0) / 2.0);
                        path.cubic_bezier_to(b, point(a.x + bend, a.y), point(b.x - bend, b.y));
                    } else {
                        path.line_to(b);
                    }
                }
                // It fails for impossible numbers only.
                if let Ok(path) = path.build() {
                    window.paint_path(path, tone);
                }
            };
            for (_, points) in &lines {
                let points: Vec<_> = points.iter().copied().map(there).collect();
                curve(&points, color::faint());
            }
            if let Some(ends) = pulled {
                curve(&ends.map(|end| bounds.origin + end), color::moon());
            }
        },
    )
    .absolute()
    .size_full()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(wires: &[&str]) -> Graph {
        let wires: Vec<_> = wires.iter().map(|w| Wire::try_from((*w).to_owned()).unwrap()).collect();
        let mut nodes: Vec<Slot> = vec![];
        for id in wires.iter().flat_map(|w| [&w.from.node, &w.to.node]).filter(|id| own_lane(id).is_none()) {
            if nodes.iter().all(|s| s.id != *id) {
                nodes.push(Slot { id: id.clone(), of: None, on: true, values: Default::default() });
            }
        }
        Graph { wires, nodes }
    }

    fn cell(layout: &Layout, id: &str) -> Cell {
        layout.cards.iter().find(|(card, _)| card == id).unwrap().1
    }

    #[test]
    fn a_row_stays_a_row_and_a_source_stands_beside_its_end() {
        let mut g = graph(&["in:0 > a:0", "a:0 > b:0", "b:0 > out:0", "pad:0 > sounds:0", "a:0 > ear:0"]);
        g.nodes.push(Slot { id: "idle".into(), of: None, on: true, values: Default::default() });
        let layout = Layout::new(&g);
        assert_eq!(["in", "a", "b", "out"].map(|id| cell(&layout, id)), [(0, 0), (1, 0), (2, 0), (3, 0)]);
        assert_eq!((cell(&layout, "pad"), cell(&layout, "ear").0), ((2, 1), 2));
        // What the others send stays below, and a node without wires at the very bottom.
        assert_eq!([PEOPLE, SPEAKERS].map(|id| cell(&layout, id)), [(0, 2), (3, 2)]);
        assert_eq!((cell(&layout, "idle").1 + 1, layout.size.0), (layout.size.1, 4));
    }

    #[test]
    fn no_two_cards_or_passing_wires_share_a_place() {
        let g = graph(&["in:0 > a:0", "a:0 > b:0", "b:0 > mix:0", "in:0 > mix:1", "mix:0 > out:0", "in:0 > out:0"]);
        let layout = Layout::new(&g);
        let mut all: Vec<Cell> = layout.cards.iter().map(|(_, c)| *c).collect();
        all.extend(layout.ways.iter().flat_map(|(_, way)| way));
        let number = all.len();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), number);
        let way = |text: &str| &layout.ways.iter().find(|(w, _)| w.to_string() == text).unwrap().1;
        assert_eq!((way("in:0 > a:0").len(), way("in:0 > mix:1").len(), way("in:0 > out:0").len()), (0, 2, 3));
        // Every wire begins at its card and ends at the other one.
        for (wire, way) in &layout.ways {
            let points = layout.points(&g, wire, way).unwrap();
            assert_eq!(points.len(), 2 + 2 * way.len());
            assert!(points.windows(2).all(|p| p[0].0 < p[1].0));
        }
        // With no wires at all there are still all sources and ends.
        assert_eq!(Layout::new(&Graph { wires: vec![], nodes: vec![] }).size, (2, 4));
    }

    #[test]
    fn delays_add_up_along_every_way() {
        let known = |id: &str| match id {
            "a" => Some(10.0),
            "b" => Some(36.0),
            "new" => None,
            _ => Some(0.0),
        };
        let of = |wires: &[&str]| delays(&graph(wires), MICROPHONE, VOICE, &known);
        assert_eq!(of(&["in:0 > a:0", "a:0 > b:0", "b:0 > out:0"]), Some((46.0, 46.0)));
        assert_eq!(of(&["in:0 > a:0", "a:0 > mix:0", "in:0 > mix:1", "mix:0 > out:0"]), Some((0.0, 10.0)));
        // Sounds beside the voice do not count, nor do those added to it.
        assert_eq!(of(&["in:0 > out:0", "in:0 > b:0", "b:0 > sounds:0", "pad:0 > out:0"]), Some((0.0, 0.0)));
        assert_eq!(of(&["in:0 > new:0", "new:0 > out:0"]), None);
        assert_eq!(of(&["pad:0 > out:0"]), None);
    }

    #[test]
    fn numbers_are_short() {
        assert_eq!([0.034, 0.996, 3.24, 12.3].map(number), ["0,03", "1,0", "3,2", "12"]);
        assert_eq!([1.0, 0.0316, 0.0].map(|p| (fullness(p) * 10.0).round()), [10.0, 5.0, 0.0]);
    }
}
