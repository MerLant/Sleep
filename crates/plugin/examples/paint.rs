//! A plugin that only draws: a mark in every region of the window, a clock above it,
//! and a page to paint on.

use std::sync::Arc;
use std::time::Instant;

use sleep_plugin::ui::{
    Color, Image, Input, Look, Part, Pointer, Region, Shape, View, button, canvas, column, field, icon_button, image,
    note, row, section, slider, space, text,
};
use sleep_plugin::{Client, Plugin};

sleep_plugin::export!(|client| Ok(Box::new(Paint::new(client))));

const SHEET: (f32, f32) = (400.0, 200.0);
const COLORS: [Color; 4] = [Color::Moon, Color::Voice, Color::Danger, Color::Rgba(0x7aa2f7ff)];

struct Paint {
    client: Client,
    start: Instant,
    lines: Vec<Shape>,
    drawing: bool,
    size: f32,
    color: Color,
    title: String,
    gradient: Arc<[u8]>,
    /// Marks everywhere, and the clock.
    marks: bool,
}

impl Paint {
    fn new(client: Client) -> Self {
        let pixels = (0..64u32 * 16).flat_map(|i| [(i % 64 * 4) as u8, (i / 64 * 16) as u8, 128, 255]);
        Self {
            client,
            start: Instant::now(),
            lines: vec![],
            drawing: false,
            size: 4.0,
            color: COLORS[0],
            title: String::new(),
            gradient: pixels.collect(),
            marks: true,
        }
    }

    fn page(&self) -> View {
        let mut shapes =
            vec![Shape::Rect { x: 0.0, y: 0.0, width: SHEET.0, height: SHEET.1, radius: 8.0, color: Color::Raised }];
        shapes.extend(self.lines.iter().cloned());
        let title = Shape::Text { x: 10.0, y: 6.0, size: 16.0, color: Color::Text, text: self.title.clone() };
        shapes.push(title);
        let colors = COLORS.iter().enumerate().map(|(i, color)| {
            let ring = if *color == self.color { Color::Text } else { Color::Line };
            row([]).width(22.0).height(22.0).radius(11.0).background(*color).border(ring).id(format!("color:{i}"))
        });
        let tools = row(colors.chain([
            slider("size", self.size, (1.0, 20.0), 1.0).width(140.0),
            note(format!("{:.0} px", self.size)).width(44.0),
            field("title", &self.title, "Подпись").width(200.0),
            space(),
            button("marks", if self.marks { "Убрать метки" } else { "Показать метки" }).small(),
            button("clear", "Очистить").small().look(Look::Danger).enabled(!self.lines.is_empty()),
        ]));
        let gradient = Image::Pixels { width: 64, height: 16, data: self.gradient.clone() };
        column([
            tools,
            canvas(SHEET, shapes).id("sheet").grow(),
            section("Картинка из памяти", [image(gradient).width(256.0).height(64.0)]),
        ])
        .gap(12.0)
        .padding(16.0)
        .grow()
    }

    fn clock(&self) -> View {
        let turn = self.start.elapsed().as_secs_f32() * std::f32::consts::TAU / 10.0;
        let hand = (24.0 + 16.0 * turn.sin(), 24.0 - 16.0 * turn.cos());
        let shapes = [
            Shape::Circle { x: 24.0, y: 24.0, radius: 22.0, color: Color::Panel },
            Shape::Line { points: vec![(24.0, 24.0), hand], width: 3.0, color: Color::Moon },
        ];
        canvas((48.0, 48.0), shapes).at(-16.0, -60.0)
    }
}

/// A small label.
fn mark(name: &str) -> View {
    text(name).cut().text_size(10.0).color(Color::Panel).background(Color::Voice).radius(4.0).paddings(4.0, 0.0)
}

impl Plugin for Paint {
    fn view(&mut self) -> Vec<Part> {
        let app = self.client.state();
        let open = icon_button("open", "sliders-vertical", "Рисовать").small().chosen(app.page.is_some());
        let mut parts = vec![Part::page("paint", "Рисование", self.page()), Part::before(Region::TopBar, open)];
        if !self.marks {
            return parts;
        }
        let me = app.me.unwrap_or_default();
        let regions = [
            (Region::TopBar, "TopBar"),
            (Region::Strip, "Strip"),
            (Region::Switches, "Switches"),
            (Region::Channels, "Channels"),
            (Region::PersonMenu(me), "PersonMenu"),
            (Region::Chat, "Chat"),
            (Region::Field, "Field"),
            (Region::Settings, "Settings"),
            (Region::Graph, "Graph"),
            (Region::Node("in".into()), "Node"),
            (Region::Card("in".into()), "Card"),
        ];
        parts.extend(regions.map(|(region, name)| Part::after(region, row([mark(name)]))));
        parts.extend(app.rooms.iter().map(|r| Part::after(Region::Room(r.id), row([mark("Room")]))));
        parts.extend(app.topics.iter().map(|t| Part::after(Region::Topic(t.id), mark("Topic"))));
        parts.extend(app.people.iter().map(|p| Part::after(Region::Person(p.id), mark("Person"))));
        let here = app.people.iter().filter(|p| p.voice.is_some());
        parts.extend(here.map(|p| Part::after(Region::Participant(p.id), mark("Participant"))));
        parts.extend(
            app.messages.iter().map(|m| {
                Part::after(Region::Message(m.id), row([mark(&format!("{} знаков", m.text.chars().count()))]))
            }),
        );
        parts.push(Part::window(self.clock()));
        self.client.ui().redraw();
        parts
    }

    fn input(&mut self, id: &str, input: Input) {
        match (id.split_once(':').unwrap_or((id, "")), input) {
            (("open", _), _) if self.client.state().page.is_some() => self.client.ui().close(),
            (("open", _), _) => self.client.ui().open("paint"),
            (("color", i), _) => self.color = i.parse().ok().and_then(|i: usize| COLORS.get(i).copied()).unwrap(),
            (("size", _), Input::Value(size)) => self.size = size,
            (("title", _), Input::Text(title)) => self.title = title,
            (("title", _), Input::Enter(title)) => {
                self.client.ui().notify(format!("Подпись: {title}"));
                self.title.clear();
            }
            (("marks", _), _) => self.marks = !self.marks,
            (("clear", _), _) => self.lines.clear(),
            (("sheet", _), Input::Pointer { pointer, x, y }) => match pointer {
                Pointer::Down => {
                    self.drawing = true;
                    self.lines.push(Shape::Line { points: vec![(x, y)], width: self.size, color: self.color });
                }
                Pointer::Move if self.drawing => {
                    if let Some(Shape::Line { points, .. }) = self.lines.last_mut() {
                        points.push((x, y));
                    }
                }
                Pointer::Move => {}
                Pointer::Up => self.drawing = false,
            },
            _ => {}
        }
    }
}
