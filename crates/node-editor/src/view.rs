//! Draws the graph and turns clicks and drags into [`Change`]s.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, Context, DragMoveEvent, ElementId, Empty, FontWeight, Hsla, MouseButton, PathBuilder,
    Pixels, Point, ScrollHandle, SharedString, Window, canvas, div, point, px,
};
use gpui_component::Sizable;
use gpui_component::scroll::ScrollableElement;
use gpui_component::tooltip::Tooltip;
use sleep_i18n::t;
use sleep_ui::{color, icon, icon_button};

use crate::layout::{CARD, Cell, GAP, Layout, corner, middle, port_height};
use crate::{Card, Change, Kind, Node, Port, Wire};

/// What the pointer has to hit.
const HANDLE: f32 = 22.0;

type OnChange = Rc<dyn Fn(&Change, &mut Window, &mut App)>;

/// The cards with their wires, and below them the kinds of nodes to add.
#[derive(IntoElement)]
pub struct NodeEditor {
    id: ElementId,
    cards: Vec<Card>,
    wires: Vec<Wire>,
    kinds: Vec<Kind>,
    scroll: ScrollHandle,
    on_change: OnChange,
}

impl NodeEditor {
    /// `scroll` is how far the cards are moved sideways.
    pub fn new(
        id: impl Into<ElementId>,
        scroll: &ScrollHandle,
        on_change: impl Fn(&Change, &mut Window, &mut App) + 'static,
    ) -> Self {
        let on_change = Rc::new(on_change);
        Self { id: id.into(), cards: vec![], wires: vec![], kinds: vec![], scroll: scroll.clone(), on_change }
    }

    pub fn cards(mut self, cards: impl IntoIterator<Item = Card>) -> Self {
        self.cards.extend(cards);
        self
    }

    pub fn wires(mut self, wires: impl IntoIterator<Item = Wire>) -> Self {
        self.wires.extend(wires);
        self
    }

    pub fn kinds(mut self, kinds: impl IntoIterator<Item = Kind>) -> Self {
        self.kinds.extend(kinds);
        self
    }
}

/// The wire that the user is dragging, and where its loose end is in the sheet.
struct Pulled {
    port: Port,
    output: bool,
    at: Point<Pixels>,
}

/// A card on its way to a wire.
struct DraggedCard {
    what: Dragged,
    name: SharedString,
}

enum Dragged {
    Node(SharedString),
    /// Not there yet.
    Kind(SharedString),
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
            (true, false) => Some(Wire { from: self.port.clone(), to: port.clone() }),
            (false, true) => Some(Wire { from: port.clone(), to: self.port.clone() }),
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

impl RenderOnce for NodeEditor {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let pulled = window.use_keyed_state(self.id.clone(), cx, |_, _| None::<Pulled>);
        // It may have been let go anywhere.
        if !cx.has_active_drag() {
            pulled.update(cx, |pulled, _| *pulled = None);
        }
        let Self { id, cards, wires, kinds, scroll, on_change } = self;
        let (nodes, faces): (Vec<Node>, Vec<Face>) = cards.into_iter().map(Face::apart).unzip();
        let pins: Vec<_> = faces.iter().map(|f| f.pinned).collect();
        let layout = Layout::new(&nodes, &pins, &wires);
        let (width, height) = layout.extent();
        let loose_end = pulled.read(cx).as_ref().and_then(|p| {
            let (x, y) = layout.port(&nodes, &p.port, p.output)?;
            let start = point(px(x), px(y));
            Some(if p.output { [start, p.at] } else { [p.at, start] })
        });
        let handles: Vec<_> = layout
            .ways
            .iter()
            .enumerate()
            .map(|(i, (wire, points))| wire_handle(i, wire, middle(points), &on_change))
            .collect();
        let cards: Vec<_> = nodes
            .iter()
            .zip(faces)
            .zip(&layout.cells)
            .map(|((node, face), cell)| card(node, face, *cell, &on_change))
            .collect();
        let sheet = div()
            .id("sheet")
            .relative()
            .flex_none()
            .w(px(width))
            .h(px(height))
            .on_drag_move(move |e: &DragMoveEvent<DraggedWire>, _, cx| {
                let DraggedWire { port, output } = e.drag(cx);
                let now = Pulled { port: port.clone(), output: *output, at: e.event.position - e.bounds.origin };
                pulled.update(cx, |pulled, cx| {
                    *pulled = Some(now);
                    cx.notify();
                });
            })
            .child(drawn_wires(layout.ways, loose_end))
            .children(cards)
            .children(handles);
        let shelf = shelf(kinds, &on_change);
        let sheet = div()
            .rounded_md()
            .bg(color::panel())
            // Beside the wires.
            .on_drop(move |dragged: &DraggedCard, window, cx| {
                if let Dragged::Kind(kind) = &dragged.what {
                    on_change(&Change::Add { kind: kind.clone(), into: None }, window, cx);
                }
            })
            .child(
                div()
                    .relative()
                    .child(
                        div()
                            .id("sheet-scroll")
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .track_scroll(&scroll)
                            .child(sheet),
                    )
                    .horizontal_scrollbar(&scroll),
            );
        div().id(id).flex().flex_col().gap_2().child(sheet).children(shelf)
    }
}

/// A [`Card`] without its node.
struct Face {
    pinned: Option<usize>,
    title: SharedString,
    faded: bool,
    selected: bool,
    body: Vec<AnyElement>,
}

impl Face {
    fn apart(card: Card) -> (Node, Self) {
        let Card { node, pinned, title, faded, selected, body } = card;
        (node, Self { pinned, title, faded, selected, body })
    }
}

fn shelf(kinds: Vec<Kind>, on_change: &OnChange) -> Option<AnyElement> {
    if kinds.is_empty() {
        return None;
    }
    let chips = kinds.into_iter().map(|Kind { id, name, about }| {
        let dragged = DraggedCard { what: Dragged::Kind(id.clone()), name: name.clone() };
        let on_change = on_change.clone();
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
            .child(icon("plus").size(px(12.0)))
            .child(name)
            .tooltip(move |window, cx| Tooltip::new(about.clone()).build(window, cx))
            .on_click(move |_, window, cx| on_change(&Change::Add { kind: id.clone(), into: None }, window, cx))
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| Ghost(dragged.name.clone())))
    });
    let label = div().text_xs().text_color(color::muted()).child(t("editor.add"));
    Some(div().flex().flex_wrap().items_center().gap_2().child(label).children(chips).into_any_element())
}

fn card(node: &Node, face: Face, cell: Cell, on_change: &OnChange) -> AnyElement {
    let id = &node.id;
    let movable = face.pinned.is_none();
    let remove = {
        let (id, on_change) = (id.clone(), on_change.clone());
        // The card itself is clicked and dragged, too.
        div().on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()).child(
            icon_button(SharedString::from(format!("remove-{id}")), "x", t("editor.remove"))
                .xsmall()
                .on_click(move |_, window, cx| on_change(&Change::Remove(id.clone()), window, cx)),
        )
    };
    let title = div()
        .flex_1()
        .min_w_0()
        .truncate()
        .text_sm()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(if face.faded { color::muted() } else { color::text() })
        .child(face.title.clone());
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
        .border_color(if face.selected { color::moon() } else { color::line() })
        .drag_over::<DraggedWire>(|style, _, _, _| style.border_color(color::moon()))
        .on_drop(connect_to(Port::new(id, 0), None, on_change))
        .child(div().flex().items_center().gap_2().child(title).child(remove))
        .children(face.body)
        .cursor_pointer()
        .on_click({
            let (id, on_change) = (id.clone(), on_change.clone());
            move |_, window, cx| on_change(&Change::Select(id.clone()), window, cx)
        })
        .when(movable, |d| {
            let dragged = DraggedCard { what: Dragged::Node(id.clone()), name: face.title };
            d.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| Ghost(dragged.name.clone())))
        });
    let dots = [(&node.inputs, false), (&node.outputs, true)].into_iter().flat_map(|(names, output)| {
        (0..).zip(names).flat_map(move |(number, name)| {
            let port = Port::new(id, number);
            let height = port_height(number, names.len());
            [port_name(name, height, output), port_dot(port, name, height, output, on_change)]
        })
    });
    let (x, y) = corner(cell);
    let place = div().absolute().left(px(x)).top(px(y)).w(px(CARD.0)).h(px(CARD.1));
    place.child(card).children(dots).into_any_element()
}

/// What happens when a wire is dropped on a port. A card takes it for whichever side fits.
fn connect_to(
    port: Port,
    output: Option<bool>,
    on_change: &OnChange,
) -> impl Fn(&DraggedWire, &mut Window, &mut App) + use<> {
    let on_change = on_change.clone();
    move |dragged, window, cx| {
        if let Some(wire) = dragged.to(&port, output.unwrap_or(!dragged.output)) {
            on_change(&Change::Connect(wire), window, cx);
        }
    }
}

/// Beside the card, above the wire.
fn port_name(name: &SharedString, height: f32, output: bool) -> AnyElement {
    let width = GAP.0 / 2.0 - 11.0;
    let label = div().absolute().top(px(height - 18.0)).w(px(width)).truncate();
    let label = if output { label.left(px(CARD.0 + 5.0)) } else { label.left(px(-5.0 - width)).text_right() };
    label.text_size(px(9.0)).text_color(color::muted()).child(name.clone()).into_any_element()
}

fn port_dot(port: Port, name: &str, height: f32, output: bool, on_change: &OnChange) -> AnyElement {
    let x = if output { CARD.0 } else { 0.0 } - HANDLE / 2.0;
    let name = SharedString::from(format!(
        "{}: {name}",
        if output { t("editor.output") } else { t("editor.input") }
    ));
    let dragged = DraggedWire { port: port.clone(), output };
    div()
        .id(SharedString::from(format!("port-{}-{}-{output}", port.node, port.number)))
        .absolute()
        .left(px(x))
        .top(px(height - HANDLE / 2.0))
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
        .on_drop(connect_to(port, Some(output), on_change))
        .child(div().size(px(9.0)).rounded_full().bg(color::muted()).border_1().border_color(color::panel()))
        .into_any_element()
}

/// Takes a wire away, or a node in.
fn wire_handle(number: usize, wire: &Wire, (x, y): (f32, f32), on_change: &OnChange) -> AnyElement {
    let name = SharedString::from(format!("wire-{number}"));
    let (gone, disconnect) = (wire.clone(), on_change.clone());
    let (into, on_change) = (wire.clone(), on_change.clone());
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
        .drag_over::<DraggedCard>(|style, _, _, _| style.bg(color::moon()))
        .tooltip(|window, cx| Tooltip::new(t("editor.disconnect")).build(window, cx))
        .on_click(move |_, window, cx| disconnect(&Change::Disconnect(gone.clone()), window, cx))
        .on_drop(move |dragged: &DraggedCard, window, cx| {
            let into = into.clone();
            let change = match &dragged.what {
                Dragged::Kind(kind) => Change::Add { kind: kind.clone(), into: Some(into) },
                Dragged::Node(node) => Change::Put { node: node.clone(), into },
            };
            on_change(&change, window, cx);
        })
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
                .child(icon("x").size(px(10.0))),
        )
        .into_any_element()
}

/// Lies below the cards.
fn drawn_wires(lines: Vec<(Wire, Vec<(f32, f32)>)>, pulled: Option<[Point<Pixels>; 2]>) -> impl IntoElement {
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
