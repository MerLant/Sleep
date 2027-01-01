//! Draws the nodes in the sound settings: gives the editor its cards, and puts what has
//! been measured into words.

use gpui::prelude::*;
use gpui::{AnyElement, Hsla, SharedString, div, px, relative};
use gpui_component::Sizable;
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::switch::Switch;
use sleep_media_audio::graph::{Graph, MICROPHONE, PEOPLE, PEOPLE_SOUNDS, Port, SOUNDS, SPEAKERS, Slot, VOICE, Wire};
use sleep_media_audio::{Check, Delay, Health, Lag, MONO, Track, extensions};
use sleep_node_editor::{Card, Kind, Node, NodeEditor};
use sleep_plugin::ui::{self, Region};
use sleep_ui::{color, section};

use super::{AppView, Cx};
use crate::app::plugin_ui::Owner;
use crate::app::view::act;

/// The nodes that are always there, with their lanes: above what concerns the user, below
/// that what concerns the others.
const SOURCES: [(&str, &str, usize); 3] =
    [(MICROPHONE, "Микрофон", 0), (PEOPLE, "Собеседники", 2), (PEOPLE_SOUNDS, "Звуки собеседников", 3)];
const ENDS: [(&str, &str, usize); 3] =
    [(VOICE, "Канал голоса", 0), (SOUNDS, "Канал звуков", 1), (SPEAKERS, "Динамики", 2)];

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
    pub(in crate::app) fn nodes_group(&self, cx: &mut Cx) -> impl IntoElement + use<> {
        let about = "Потяните за точку на карточке, чтобы провести провод, или перетащите карточку на провод. \
                     Голоса не смешиваются: каждого обрабатывает своя копия нод";
        let changed = cx.listener(|this, change, _, cx| this.change_nodes(change, cx));
        let editor = NodeEditor::new("nodes", &self.nodes.sheet, changed)
            .cards(self.cards(cx))
            .wires(self.client.settings.sound.wires.iter().cloned())
            .kinds(self.kinds());
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(section("Путь звука"))
            .child(self.check_row(cx))
            .child(editor)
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
    fn kinds(&self) -> impl Iterator<Item = Kind> {
        let there = |kind: &str| self.client.settings.sound.nodes.iter().any(|s| s.on && s.kind() == kind);
        let kinds = extensions().into_iter().filter(|e| self.client.settings.usable(e.id).is_some());
        let kinds = kinds.filter(move |e| !e.inputs.is_empty() || !there(e.id));
        kinds.map(|e| Kind { id: e.id.into(), name: e.name.into(), about: e.about.into() })
    }

    fn cards(&self, cx: &mut Cx) -> Vec<Card> {
        let sources = SOURCES.map(|fixed| (fixed, 0, 1));
        let ends = ENDS.map(|fixed| (fixed, 1, 0));
        let fixed = sources.into_iter().chain(ends).map(|((id, title, lane), inputs, outputs)| Card {
            node: Node { id: id.into(), inputs: port_names(MONO, inputs), outputs: port_names(MONO, outputs) },
            pinned: Some(lane),
            title: title.into(),
            faded: false,
            selected: false,
            body: self.end_body(id, cx),
        });
        let mut cards: Vec<Card> = fixed.collect();
        cards.extend(self.client.settings.sound.nodes.iter().filter(|s| s.on).map(|slot| self.card(slot)));
        cards
    }

    fn card(&self, slot: &Slot) -> Card {
        let extension = self.client.settings.usable(slot.kind());
        let (inputs, outputs) = shown_ports(&self.client.settings.sound, slot);
        Card {
            node: Node {
                id: slot.id.clone().into(),
                inputs: port_names(extension.map_or(&[], |e| e.inputs), inputs),
                outputs: port_names(extension.map_or(&[], |e| e.outputs), outputs),
            },
            pinned: None,
            title: extension.map_or_else(|| slot.kind().to_owned().into(), |e| e.name.into()),
            faded: extension.is_none(),
            selected: self.nodes.selected.as_ref() == Some(&slot.id),
            body: self.node_body(&slot.id),
        }
    }

    fn end_body(&self, id: &str, cx: &mut Cx) -> Vec<AnyElement> {
        let level = div().flex().py_1().child(level(self.nodes.readings.level(id))).into_any_element();
        let below = match id {
            VOICE => Switch::new("only-speech")
                .small()
                .checked(self.client.settings.only_speech)
                .label("Только речь")
                .tooltip("Передаёт голос, пока вы говорите. Без этого микрофон открыт всегда")
                .on_click(cx.listener(|this, on: &bool, _, cx| {
                    this.client.settings.only_speech = *on;
                    this.client.save_settings();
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
        let graph = &self.client.settings.sound;
        if !graph.slot(id).is_some_and(|s| self.client.settings.usable(s.kind()).is_some()) {
            return text("Плагин выключен или удалён, звук проходит мимо", color::muted());
        }
        if !graph.wires.iter().any(|w| w.touches(id)) {
            return text("Не подключено. Перетащите на провод", color::moon());
        }
        let Some(meter) = self.nodes.readings.node(id) else { return vec![] };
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
        let graph = self.client.settings.running();
        let mut lines = vec![];
        for (track, name, end) in
            [(Track::Microphone, "Ваш голос", VOICE), (Track::Voices, "Голоса собеседников", SPEAKERS)]
        {
            let Some(way) = self.nodes.readings.way(&graph, track, end) else { continue };
            let late = match way.lag {
                Lag::Known { longest, .. } => format!("задержка {} мс", longest.round()),
                Lag::Unknown => "задержка пока не известна".into(),
                Lag::Nowhere => "никуда не подключено".into(),
            };
            let text = format!(
                "{name}: обработка {} мс из 10, пик {}, из них поиск речи {} · {late}",
                number(way.total.mean),
                number(way.total.peak),
                number(way.detector.mean),
            );
            lines.push(hint(text, color::muted()));
            if let Lag::Known { shortest, longest } = way.lag
                && longest - shortest > 1.0
            {
                let apart = (longest - shortest).round();
                let text = format!("{name}: разные пути расходятся на {apart} мс, может звучать гулко");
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
        let slot = self.client.settings.sound.slot(self.nodes.selected.as_ref()?).filter(|s| s.on)?;
        let extension = self.client.settings.usable(slot.kind())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_short() {
        assert_eq!([0.034, 0.996, 3.24, 12.3].map(number), ["0,03", "1,0", "3,2", "12"]);
        assert_eq!([1.0, 0.0316, 0.0].map(|p| (fullness(p) * 10.0).round()), [10.0, 5.0, 0.0]);
    }
}
