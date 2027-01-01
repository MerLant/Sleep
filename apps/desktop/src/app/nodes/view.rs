//! Draws the nodes in the sound settings: gives the editor its cards, and puts what has
//! been measured into words.

use gpui::prelude::*;
use gpui::{AnyElement, Hsla, SharedString, div};
use gpui_component::Sizable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::switch::Switch;
use sleep_media_audio::graph::{EDGES, Graph, MICROPHONE, Port, ROOM, Slot, Wire};
use sleep_media_audio::{Check, Health, extensions};
use sleep_node_editor::{Card, Kind, Node, NodeEditor};
use sleep_plugin::ui::{self, Region};
use sleep_ui::{color, section};

use super::{AppView, Cx};
use crate::app::plugin_ui::Owner;
use crate::app::view::act;

/// Of a node whose plugin is missing, those that are in use.
fn shown_ports(graph: &Graph, slot: &Slot) -> (u32, u32) {
    if let Some(extension) = slot.extension() {
        return (extension.inputs.len() as u32, extension.outputs.len() as u32);
    }
    let used = |port: fn(&Wire) -> &Port| {
        graph.wires.iter().map(port).filter(|p| p.node == slot.id).map(|p| p.number + 1).max().unwrap_or(1)
    };
    (used(|w| &w.to), used(|w| &w.from))
}

/// Nobody knows them if the plugin is missing.
fn port_names(known: &[&'static str], count: u32) -> Vec<SharedString> {
    (0..count as usize).map(|n| known.get(n).copied().unwrap_or("?").into()).collect()
}

fn hint(text: impl Into<SharedString>, tone: Hsla) -> gpui::Div {
    div().text_xs().text_color(tone).child(text.into())
}

impl AppView {
    pub(in crate::app) fn nodes_group(&self, cx: &mut Cx) -> impl IntoElement + use<> {
        let about = "Потяните за точку на карточке, чтобы провести провод, или перетащите карточку на провод. \
                     Голоса не смешиваются: каждого обрабатывает своя копия нод";
        let changed = cx.listener(|this, change, _, cx| this.change_nodes(change, cx));
        let [before, after] = self.around(&Region::Graph, cx);
        let editor = NodeEditor::new("nodes", &self.nodes.sheet, changed)
            .cards(self.cards(cx))
            .wires(self.client.settings().sound.wires.iter().cloned())
            .kinds(self.kinds());
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(section("Путь звука"))
            .child(self.check_row(cx))
            .children(before)
            .child(editor)
            .children(after)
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

    /// Kinds of nodes to add.
    fn kinds(&self) -> impl Iterator<Item = Kind> {
        let kinds = extensions().into_iter().filter(|e| self.client.settings().usable(e.id).is_some());
        kinds.map(|e| Kind { id: e.id.into(), name: e.name.into(), about: e.about.into() })
    }

    fn cards(&self, cx: &mut Cx) -> Vec<Card> {
        self.client.settings().sound.nodes.iter().filter(|s| s.on).map(|slot| self.card(slot, cx)).collect()
    }

    fn card(&self, slot: &Slot, cx: &mut Cx) -> Card {
        let extension = self.client.settings().usable(slot.kind());
        let graph = &self.client.settings().sound;
        let (inputs, outputs) = shown_ports(graph, slot);
        // Of the second and later ones of a kind.
        let number = slot.id.strip_prefix(slot.kind()).unwrap_or_default().replace('-', " ");
        // Above what concerns the user, below that what concerns the others.
        let edge = EDGES.contains(&slot.kind());
        let lane = if [MICROPHONE, ROOM].contains(&slot.kind()) { 0 } else { graph.exits().count() };
        Card {
            node: Node {
                id: slot.id.clone().into(),
                inputs: port_names(extension.map_or(&[], |e| e.inputs), inputs),
                outputs: port_names(extension.map_or(&[], |e| e.outputs), outputs),
            },
            pinned: edge.then_some(lane),
            title: format!("{}{number}", extension.map_or(slot.kind(), |e| e.name)).into(),
            faded: extension.is_none(),
            selected: self.nodes.selected.as_ref() == Some(&slot.id),
            body: self.node_body(&slot.id, cx),
        }
    }

    fn node_body(&self, id: &str, cx: &mut Cx) -> Vec<AnyElement> {
        let text = |text: &str, tone| vec![hint(text.to_owned(), tone).into_any_element()];
        let graph = &self.client.settings().sound;
        if !graph.slot(id).is_some_and(|s| self.client.settings().usable(s.kind()).is_some()) {
            return text("Плагин выключен или удалён, звук проходит мимо", color::muted());
        }
        if !graph.wires.iter().any(|w| w.touches(id)) {
            return text("Не подключено. Перетащите на провод", color::moon());
        }
        match self.nodes.health.get(id) {
            Some(Health::Loading) => text("Загружается…", color::muted()),
            Some(Health::Failed) => text("Отключилось из-за ошибки, звук проходит мимо", color::danger()),
            _ => self.around(&Region::Card(id.into()), cx).into_iter().flatten().collect(),
        }
    }

    /// The settings of the chosen node, and what its plugin draws there.
    fn selected_node(&self, cx: &mut Cx) -> Option<AnyElement> {
        let slot = self.client.settings().sound.slot(self.nodes.selected.as_ref()?).filter(|s| s.on)?;
        let extension = self.client.settings().usable(slot.kind())?;
        let [before, after] = self.around(&Region::Node(extension.id.into()), cx);
        let params = (!extension.params.is_empty()).then(|| {
            let values = extension.values(&slot.values);
            let view = ui::column(extension.params.iter().zip(values).map(|(p, value)| ui::param(p, value)));
            self.draw(Owner::Node(slot.id.as_str().into()), &format!("params-{}", slot.id), &view, true, cx)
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
