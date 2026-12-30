//! What a plugin draws in the client's window, and where.
//!
//! A [`Ui`] describes its elements as [`View`]s and puts them into [`Place`]s; the
//! client draws them, and reports what the user does with them. For whatever the
//! elements cannot do there is a [`canvas`]. The plugin never sees the client's GUI
//! library, so it needs no rebuild when that changes, and cannot hold up the window.

use std::any::Any;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::events::Events;
use crate::sound::Sounds;
use crate::video::Request;
use crate::{Control, Param};

// ---- the plugin's side ----

/// Lives as long as the plugin is switched on, on a thread of its own: everything
/// here may be slow, only the plugin's own elements wait for it.
pub trait Ui: Send {
    /// Everything there is to show now. Asked anew after every input, whenever
    /// something in [`App`] has changed, and after [`Client::redraw`].
    fn view(&mut self, app: &App) -> Vec<Part>;
    /// `id` is that of the element.
    fn input(&mut self, id: &str, input: Input, app: &App);
}

/// What a plugin gets for its [`Ui`].
pub struct Setup {
    /// The plugin's folder. An update replaces it.
    pub directory: PathBuf,
    /// For the plugin's own files. Stays when the plugin is updated; may not exist yet.
    pub data: PathBuf,
    pub client: Client,
}

pub type Open = fn(Setup) -> Result<Box<dyn Ui>, String>;

/// Asks the client for something, from any thread. Silent once the plugin is off.
#[derive(Clone)]
pub struct Client(Events<Action>);

pub enum Action {
    Redraw,
    Notify(String),
    Open(String),
    Close,
    Configure { node: String, param: String, value: f32 },
    Message { node: String, message: Box<dyn Any + Send> },
    ChooseFiles { id: String, prompt: String },
    Share { request: Request, sounds: Sounds },
    StopSharing,
}

impl Client {
    /// For the client.
    pub fn new(events: Events<Action>) -> Self {
        Self(events)
    }

    /// Has [`Ui::view`] called again, for what changes by itself. For an animation,
    /// call it from `view`: that gives up to 60 pictures per second, and none while the
    /// window is hidden.
    pub fn redraw(&self) {
        self.0.send(Action::Redraw);
    }

    /// Shows a message for some seconds.
    pub fn notify(&self, text: impl Into<String>) {
        self.0.send(Action::Notify(text.into()));
    }

    /// Opens one of the plugin's own [pages](Place::Page).
    pub fn open(&self, page: impl Into<String>) {
        self.0.send(Action::Open(page.into()));
    }

    /// Closes the page, if it is one of the plugin's.
    pub fn close(&self) {
        self.0.send(Action::Close);
    }

    /// Changes a parameter of the plugin's node for the microphone. The new value
    /// comes back in [`App::nodes`].
    pub fn configure(&self, node: impl Into<String>, param: impl Into<String>, value: f32) {
        self.0.send(Action::Configure { node: node.into(), param: param.into(), value });
    }

    /// Hands something to the plugin's node for the microphone, as
    /// [`Event::Message`](crate::Event::Message). Lost while there is none, or while
    /// the user is muted.
    pub fn message(&self, node: impl Into<String>, message: impl Any + Send) {
        self.0.send(Action::Message { node: node.into(), message: Box::new(message) });
    }

    /// Lets the user choose files. They come as [`Input::Files`] with this id, unless
    /// the user changes their mind.
    pub fn choose_files(&self, id: impl Into<String>, prompt: impl Into<String>) {
        self.0.send(Action::ChooseFiles { id: id.into(), prompt: prompt.into() });
    }

    /// Shows this to the others in the room, with this sound. If the plugin shows
    /// something already, changes it without a pause. What is shown comes back in
    /// [`App::shown`].
    pub fn share(&self, request: Request, sounds: Sounds) {
        self.0.send(Action::Share { request, sounds });
    }

    /// Ends what the plugin [shares](Self::share). It ends by itself when the user leaves
    /// the room, and when the plugin is switched off or its [`Ui`] fails.
    pub fn stop_sharing(&self) {
        self.0.send(Action::StopSharing);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Input {
    /// A button, or anything else with an id, was clicked.
    Click,
    /// The new value of a switch (0 or 1), a number or a slider.
    Value(f32),
    /// The new text of a field.
    Text(String),
    /// Enter was pressed in a field with this text.
    Enter(String),
    /// The answer to [`Client::choose_files`].
    Files(Vec<PathBuf>),
    /// On a canvas, in its own coordinates.
    Pointer { pointer: Pointer, x: f32, y: f32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pointer {
    Down,
    /// Over the canvas, or anywhere while the button is held.
    Move,
    Up,
}

// ---- what the client tells ----

/// What the user sees. Ids are the server's.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct App {
    /// The user. `None` until they have signed in.
    pub me: Option<i64>,
    pub people: Vec<Person>,
    pub rooms: Vec<Channel>,
    pub topics: Vec<Channel>,
    /// The room the user is in or joining.
    pub room: Option<i64>,
    /// Others can hear the user.
    pub connected: bool,
    pub muted: bool,
    pub deafened: bool,
    /// The topic that is open, and the messages of it that are loaded.
    pub topic: Option<i64>,
    pub messages: Arc<[Message]>,
    /// Whose screen is watched.
    pub watching: Option<i64>,
    /// Which of the plugin's own pages is open.
    pub page: Option<String>,
    /// What the user shows with this plugin.
    pub shown: Option<Request>,
    /// The plugin's own nodes that the user has added, now or before.
    pub nodes: Vec<Node>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub id: i64,
    pub name: String,
    pub online: bool,
    pub voice: Option<Voice>,
}

/// Somebody who is in a room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Voice {
    pub room: i64,
    pub speaking: bool,
    pub muted: bool,
    pub deafened: bool,
    pub sharing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub id: i64,
    pub author: i64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub id: String,
    /// Whether it is among the user's nodes now.
    pub on: bool,
    /// Of every parameter, by id.
    pub values: BTreeMap<String, f32>,
}

impl App {
    /// The plugin's node with this id. If the user has added it more than once, the first.
    pub fn node(&self, id: &str) -> Option<&Node> {
        let mut all = self.nodes.iter().filter(|n| n.id == id);
        all.clone().find(|n| n.on).or_else(|| all.next())
    }
}

// ---- where ----

#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    pub place: Place,
    pub view: View,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    /// Next to something of the client's.
    At(Region, Side),
    /// A page of the plugin's own, in the middle of the window. [`Client::open`]
    /// opens it. Let the view [grow](View::grow) to fill it.
    Page { id: String, title: String },
    /// Above the whole window; use [`View::at`]. Clicks beside the elements go
    /// through. A screen that is watched may be drawn above it.
    Window,
}

/// Parts of the client's window. Those with an id exist once for each.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Region {
    TopBar,
    /// The bar at the bottom.
    Strip,
    /// In the strip, the buttons for the room the user is in.
    Switches,
    /// The list of rooms and topics.
    Channels,
    /// A room in the list, with those who are in it.
    Room(i64),
    Topic(i64),
    /// Somebody, wherever they are listed.
    Person(i64),
    /// What opens with a click on somebody in the user's room.
    PersonMenu(i64),
    /// Messages and their field.
    Chat,
    Message(i64),
    /// The field for a new message.
    Field,
    /// The bar below the watched screen.
    Screen,
    Settings,
    /// The settings of a node.
    Node(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// On the left, or above.
    Before,
    After,
    /// On top of it. The region keeps its size.
    Over,
}

impl Part {
    pub fn before(region: Region, view: View) -> Self {
        Self { place: Place::At(region, Side::Before), view }
    }

    pub fn after(region: Region, view: View) -> Self {
        Self { place: Place::At(region, Side::After), view }
    }

    pub fn over(region: Region, view: View) -> Self {
        Self { place: Place::At(region, Side::Over), view }
    }

    pub fn page(id: impl Into<String>, title: impl Into<String>, view: View) -> Self {
        Self { place: Place::Page { id: id.into(), title: title.into() }, view }
    }

    pub fn window(view: View) -> Self {
        Self { place: Place::Window, view }
    }
}

// ---- what ----

/// An element. The functions of this module make them, its methods change how they
/// look.
#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub what: What,
    pub style: Style,
    /// Comes back with the [`Input`]. Anything with an id can be clicked. Two elements
    /// of a plugin with the same id are the same to it.
    pub id: Option<String>,
    pub tooltip: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum What {
    Row(Vec<View>),
    Column(Vec<View>),
    /// Side by side, on as many lines as it takes.
    Wrap(Vec<View>),
    /// On top of each other, the last one uppermost.
    Layers(Vec<View>),
    Text(String),
    /// The name of a Lucide icon.
    Icon(String),
    Image(Image),
    Button {
        label: String,
        icon: Option<String>,
        look: Look,
        small: bool,
        chosen: bool,
        enabled: bool,
    },
    /// A switch, or a number with buttons to change it.
    Control {
        value: f32,
        control: Control,
    },
    Slider {
        value: f32,
        min: f32,
        max: f32,
        step: f32,
        /// Otherwise it stays where it is.
        enabled: bool,
    },
    /// Every [`Input::Text`] should become the text of the next view; another text
    /// replaces what the user has typed.
    Field {
        text: String,
        placeholder: String,
    },
    /// Drawn in coordinates from 0 to `size`, which are scaled to the element.
    Canvas {
        size: (f32, f32),
        shapes: Arc<[Shape]>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Image {
    File(PathBuf),
    /// Rows of 8-bit BGRA without gaps. Keep the `Arc` as long as the picture is the
    /// same.
    Pixels {
        width: u32,
        height: u32,
        data: Arc<[u8]>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Look {
    #[default]
    Outline,
    /// Without a frame.
    Plain,
    /// For the main thing to do.
    Primary,
    Danger,
}

/// The client's palette, which goes with everything around it, or any other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Ground,
    Panel,
    Raised,
    Line,
    Text,
    Muted,
    Faint,
    Moon,
    Voice,
    Danger,
    /// `0xRRGGBBAA`
    Rgba(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Start,
    Center,
    End,
    /// Along the direction of a row or column only.
    Between,
}

/// Sizes are in logical pixels.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Style {
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub min_height: Option<f32>,
    pub max_width: Option<f32>,
    pub max_height: Option<f32>,
    pub grow: bool,
    pub scroll: bool,
    /// Left and right, then above and below.
    pub padding: (f32, f32),
    pub gap: f32,
    pub align: Option<Align>,
    pub justify: Option<Align>,
    pub background: Option<Color>,
    pub color: Option<Color>,
    pub border: Option<Color>,
    pub radius: f32,
    pub text_size: Option<f32>,
    pub bold: bool,
    pub cut: bool,
    pub opacity: Option<f32>,
    pub at: Option<(f32, f32)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Shape {
    Rect {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        radius: f32,
        color: Color,
    },
    Circle {
        x: f32,
        y: f32,
        radius: f32,
        color: Color,
    },
    Line {
        points: Vec<(f32, f32)>,
        width: f32,
        color: Color,
    },
    Polygon {
        points: Vec<(f32, f32)>,
        color: Color,
    },
    /// One line; `x` and `y` are its top left.
    Text {
        x: f32,
        y: f32,
        size: f32,
        color: Color,
        text: String,
    },
}

impl From<What> for View {
    fn from(what: What) -> Self {
        Self { what, style: Style::default(), id: None, tooltip: None }
    }
}

pub fn row(children: impl IntoIterator<Item = View>) -> View {
    View::from(What::Row(children.into_iter().collect())).gap(8.0).align(Align::Center)
}

pub fn column(children: impl IntoIterator<Item = View>) -> View {
    View::from(What::Column(children.into_iter().collect())).gap(8.0)
}

pub fn wrap(children: impl IntoIterator<Item = View>) -> View {
    View::from(What::Wrap(children.into_iter().collect())).gap(8.0)
}

pub fn layers(children: impl IntoIterator<Item = View>) -> View {
    What::Layers(children.into_iter().collect()).into()
}

pub fn text(text: impl Into<String>) -> View {
    What::Text(text.into()).into()
}

/// Small and grey.
pub fn note(what: impl Into<String>) -> View {
    text(what).text_size(12.0).color(Color::Muted)
}

pub fn icon(name: impl Into<String>) -> View {
    What::Icon(name.into()).into()
}

pub fn image(image: Image) -> View {
    What::Image(image).into()
}

/// Nothing, which takes the room that is left.
pub fn space() -> View {
    row([]).grow()
}

pub fn button(id: impl Into<String>, label: impl Into<String>) -> View {
    let what = What::Button {
        label: label.into(),
        icon: None,
        look: Look::default(),
        small: false,
        chosen: false,
        enabled: true,
    };
    View::from(what).id(id)
}

/// Without a frame. The tooltip has to say what the button does.
pub fn icon_button(id: impl Into<String>, icon: impl Into<String>, tooltip: impl Into<String>) -> View {
    button(id, "").with_icon(icon).tooltip(tooltip).look(Look::Plain)
}

/// One of several small buttons that exclude each other, or do not.
pub fn choice(id: impl Into<String>, label: impl Into<String>, chosen: bool) -> View {
    button(id, label).small().look(if chosen { Look::Primary } else { Look::Outline })
}

pub fn control(id: impl Into<String>, value: f32, control: Control) -> View {
    View::from(What::Control { value, control }).id(id)
}

/// A control with its name, for the parameter of a node or the like.
pub fn param(param: &Param, value: f32) -> View {
    row([text(param.name).cut().grow(), control(param.id, value, param.control)]).text_size(12.0)
}

pub fn slider(id: impl Into<String>, value: f32, (min, max): (f32, f32), step: f32) -> View {
    View::from(What::Slider { value, min, max, step, enabled: true }).id(id)
}

pub fn field(id: impl Into<String>, text: impl Into<String>, placeholder: impl Into<String>) -> View {
    View::from(What::Field { text: text.into(), placeholder: placeholder.into() }).id(id)
}

/// As large as its coordinates, unless it gets another size or [grows](View::grow).
/// With an id, it reports the [pointer](Input::Pointer).
pub fn canvas(size: (f32, f32), shapes: impl Into<Arc<[Shape]>>) -> View {
    What::Canvas { size, shapes: shapes.into() }.into()
}

/// A title with something below it.
pub fn section(title: impl Into<String>, children: impl IntoIterator<Item = View>) -> View {
    let title = text(title).text_size(12.0).bold().color(Color::Faint);
    column(std::iter::once(title).chain(children))
}

impl View {
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn tooltip(mut self, text: impl Into<String>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    // Of buttons; the others ignore these.

    pub fn look(mut self, to: Look) -> Self {
        if let What::Button { look, .. } = &mut self.what {
            *look = to;
        }
        self
    }

    pub fn with_icon(mut self, name: impl Into<String>) -> Self {
        if let What::Button { icon, .. } = &mut self.what {
            *icon = Some(name.into());
        }
        self
    }

    pub fn small(mut self) -> Self {
        if let What::Button { small, .. } = &mut self.what {
            *small = true;
        }
        self
    }

    pub fn chosen(mut self, yes: bool) -> Self {
        if let What::Button { chosen, .. } = &mut self.what {
            *chosen = yes;
        }
        self
    }

    /// Of sliders, too.
    pub fn enabled(mut self, yes: bool) -> Self {
        if let What::Button { enabled, .. } | What::Slider { enabled, .. } = &mut self.what {
            *enabled = yes;
        }
        self
    }

    // Of everything.

    pub fn width(mut self, width: f32) -> Self {
        self.style.width = Some(width);
        self
    }

    pub fn height(mut self, height: f32) -> Self {
        self.style.height = Some(height);
        self
    }

    pub fn min_height(mut self, height: f32) -> Self {
        self.style.min_height = Some(height);
        self
    }

    pub fn max_width(mut self, width: f32) -> Self {
        self.style.max_width = Some(width);
        self
    }

    pub fn max_height(mut self, height: f32) -> Self {
        self.style.max_height = Some(height);
        self
    }

    /// Takes the room that is left in the row or column.
    pub fn grow(mut self) -> Self {
        self.style.grow = true;
        self
    }

    /// What does not fit can be scrolled to. Needs a height, or to [grow](Self::grow).
    pub fn scroll(mut self) -> Self {
        self.style.scroll = true;
        self
    }

    pub fn padding(self, all: f32) -> Self {
        self.paddings(all, all)
    }

    pub fn paddings(mut self, sides: f32, ends: f32) -> Self {
        self.style.padding = (sides, ends);
        self
    }

    /// Between the children.
    pub fn gap(mut self, gap: f32) -> Self {
        self.style.gap = gap;
        self
    }

    /// Of the children, across the direction of the row or column.
    pub fn align(mut self, align: Align) -> Self {
        self.style.align = Some(align);
        self
    }

    /// Of the children, along the direction.
    pub fn justify(mut self, justify: Align) -> Self {
        self.style.justify = Some(justify);
        self
    }

    pub fn background(mut self, color: Color) -> Self {
        self.style.background = Some(color);
        self
    }

    /// Of text and icons in it.
    pub fn color(mut self, color: Color) -> Self {
        self.style.color = Some(color);
        self
    }

    pub fn border(mut self, color: Color) -> Self {
        self.style.border = Some(color);
        self
    }

    pub fn radius(mut self, radius: f32) -> Self {
        self.style.radius = radius;
        self
    }

    /// Of icons, too.
    pub fn text_size(mut self, size: f32) -> Self {
        self.style.text_size = Some(size);
        self
    }

    pub fn bold(mut self) -> Self {
        self.style.bold = true;
        self
    }

    /// Keeps text on one line, and cuts it where the room ends.
    pub fn cut(mut self) -> Self {
        self.style.cut = true;
        self
    }

    pub fn opacity(mut self, opacity: f32) -> Self {
        self.style.opacity = Some(opacity);
        self
    }

    /// Out of the flow, this far from the top left of what it is in. Negative numbers
    /// count from the right and from the bottom.
    pub fn at(mut self, x: f32, y: f32) -> Self {
        self.style.at = Some((x, y));
        self
    }

    pub fn children(&self) -> &[Self] {
        match &self.what {
            What::Row(c) | What::Column(c) | What::Wrap(c) | What::Layers(c) => c,
            _ => &[],
        }
    }

    /// Visits it and everything in it.
    pub fn walk<'a>(&'a self, visit: &mut impl FnMut(&'a Self)) {
        visit(self);
        self.children().iter().for_each(|c| c.walk(visit));
    }

    /// The text of a button or a text.
    pub fn label(&self) -> Option<&str> {
        match &self.what {
            What::Text(text) => Some(text),
            What::Button { label, .. } => Some(label),
            _ => None,
        }
    }

    /// What the user reads first in it: a label, or the tooltip of what has none.
    pub fn reads(&self) -> Option<&str> {
        let own = self.label().filter(|l| !l.is_empty()).or(self.tooltip.as_deref());
        own.or_else(|| self.children().iter().find_map(Self::reads))
    }

    /// The id of the first thing in it that can be clicked and that [reads](Self::reads)
    /// so.
    pub fn find(&self, fits: impl Fn(&str) -> bool) -> Option<&str> {
        let mut found = None;
        self.walk(&mut |v| {
            if found.is_none() && v.id.is_some() && v.reads().is_some_and(&fits) {
                found = v.id.as_deref();
            }
        });
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn things_are_found_by_what_the_user_reads() {
        let view = column([
            text("Звук"),
            row([choice("none", "Без звука", true), icon_button("bin", "trash", "Удалить")]),
            column([icon("app-window"), text("Окно")]).id("source:1"),
        ]);
        assert_eq!(view.find(|t| t.starts_with("Без")), Some("none"));
        assert_eq!(view.find(|t| t == "Удалить"), Some("bin"));
        assert_eq!(view.find(|t| t == "Окно"), Some("source:1"));
        // It cannot be clicked.
        assert_eq!(view.find(|t| t == "Звук"), None);
    }
}
