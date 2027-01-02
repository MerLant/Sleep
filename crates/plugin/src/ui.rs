//! What a plugin draws in the client's window, and where.
//!
//! A [`Plugin`](crate::Plugin) describes its elements as [`View`]s and puts them into
//! [`Place`]s; the client draws them, and reports what the user does with them. For
//! whatever the elements cannot do there is a [`canvas`]. The plugin never sees the
//! client's GUI library, so it needs no rebuild when that changes, and cannot hold up the
//! window.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, PoisonError};

use crate::Client;
use crate::events::Events;
use crate::i18n::Catalog;

/// Two that are alike may seem to differ, but never the other way round.
#[allow(unpredictable_function_pointer_comparisons)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Control {
    /// The value is 0 or 1.
    Switch,
    Range {
        min: f32,
        max: f32,
        step: f32,
        unit: &'static str,
    },
    /// One of several things with names, which may come and go, such as devices. The value is
    /// what [`chosen`] makes of the name, or 0 for `none` of them.
    Choice {
        none: &'static str,
        /// Called whenever it is drawn, so it must be quick.
        names: fn() -> Vec<String>,
    },
}

/// The value of a [choice](Control::Choice). The same for the same name, always.
pub fn chosen(name: &str) -> f32 {
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, b| (hash ^ u32::from(b)).wrapping_mul(0x0100_0193));
    // As many bits as an f32 keeps, and never 0.
    (hash >> 9 | 1 << 22) as f32
}

#[derive(Debug, Clone, Copy)]
pub struct Param {
    /// Identifies the value in settings; never changes.
    pub id: &'static str,
    pub name: &'static str,
    pub initial: f32,
    pub control: Control,
}

impl Param {
    /// Makes any stored value usable.
    pub fn repair(&self, value: Option<f32>) -> f32 {
        let value = value.filter(|v| v.is_finite()).unwrap_or(self.initial);
        match self.control {
            Control::Switch => f32::from(value != 0.0),
            Control::Range { min, max, .. } => value.max(min).min(max),
            Control::Choice { .. } => value,
        }
    }
}

// ---- what a plugin asks for ----

/// See [`Client::ui`].
pub struct Ui<'a>(pub(crate) &'a Client);

pub enum Action {
    Redraw,
    Notify(String),
    Open(String),
    Close,
    ShowStage,
    Join(i64),
    ChooseFiles { id: String, prompt: String },
}

impl Ui<'_> {
    /// Has [`Plugin::view`](crate::Plugin::view) called again, for what changes by itself.
    /// For an animation, call it from `view`: that gives up to 60 pictures per second, and
    /// none while the window is hidden.
    pub fn redraw(&self) {
        self.0.send_ui(Action::Redraw);
    }

    /// Shows a message for some seconds.
    pub fn notify(&self, text: impl Into<String>) {
        self.0.send_ui(Action::Notify(text.into()));
    }

    /// Opens one of the plugin's own [pages](Place::Page).
    pub fn open(&self, page: impl Into<String>) {
        self.0.send_ui(Action::Open(page.into()));
    }

    /// Closes the page, if it is one of the plugin's.
    pub fn close(&self) {
        self.0.send_ui(Action::Close);
    }

    /// Closes whatever page is open, so that the [stage](Place::Stage) is in sight.
    pub fn show_stage(&self) {
        self.0.send_ui(Action::ShowStage);
    }

    /// Goes to this room, as if the user had clicked on it: they may be asked first.
    pub fn join(&self, room: i64) {
        self.0.send_ui(Action::Join(room));
    }

    /// Lets the user choose files. They come as [`Input::Files`] with this id, unless
    /// the user changes their mind.
    pub fn choose_files(&self, id: impl Into<String>, prompt: impl Into<String>) {
        self.0.send_ui(Action::ChooseFiles { id: id.into(), prompt: prompt.into() });
    }
}

// ---- what the user does ----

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
    /// The answer to [`Ui::choose_files`].
    Files(Vec<PathBuf>),
    /// On a canvas, in its own coordinates.
    Pointer { pointer: Pointer, x: f32, y: f32 },
    /// A user action in a [`What::Graph`] editor.
    Graph(GraphChange),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphPort {
    pub node: String,
    pub number: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphWire {
    pub from: GraphPort,
    pub to: GraphPort,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GraphCard {
    pub id: String,
    pub title: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub pinned: Option<usize>,
    pub faded: bool,
    pub selected: bool,
    pub body: Vec<View>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphKind {
    pub id: String,
    pub name: String,
    pub about: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Graph {
    pub cards: Vec<GraphCard>,
    pub wires: Vec<GraphWire>,
    pub kinds: Vec<GraphKind>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphChange {
    Connect(GraphWire),
    Disconnect(GraphWire),
    Add { kind: String, into: Option<GraphWire> },
    Put { node: String, into: GraphWire },
    Remove(String),
    Select(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pointer {
    Down,
    /// Over the canvas, or anywhere while the button is held.
    Move,
    Up,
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
    /// A page of the plugin's own, in the middle of the window. [`Ui::open`]
    /// opens it. Let the view [grow](View::grow) to fill it.
    Page { id: String, title: String },
    /// The middle of the window while no page is open, without a title. It stays when a page
    /// covers it, and the user can hide the messages beside it. If several plugins have
    /// something there, the one that was switched on last is seen.
    Stage,
    /// Above the whole window; use [`View::at`]. Clicks beside the elements go
    /// through. A [surface](Surface) may be drawn above it.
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
    /// Somebody in a room, in the list of rooms.
    Participant(i64),
    /// What opens with a click on somebody in the user's room.
    PersonMenu(i64),
    /// Messages and their field.
    Chat,
    Message(i64),
    /// The field for a new message.
    Field,
    Settings,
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

    pub fn stage(view: View) -> Self {
        Self { place: Place::Stage, view }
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
    /// Built-in Lucide icon name or raw `<svg…>` markup.
    Icon(String),
    Image(Image),
    Surface(Surface),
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
    /// Interactive node graph editor. Reports user edits via [`Input::Graph`].
    Graph(Graph),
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

/// A moving picture that the plugin draws by itself. Keep it as long as it is the same one: a
/// clone is, a new one is not.
#[derive(Clone)]
pub struct Surface(Arc<Mutex<Open>>);

type Open = Box<dyn FnMut(bool, Pictures) -> Result<*mut c_void, String> + Send>;

impl Surface {
    /// `open` is called on the main thread when the surface is shown for the first time. If
    /// the flag is set, it may return a view for the plugin to draw in, an `NSView` or an
    /// `HWND`, new and of that thread. Otherwise, or if it returns null, the plugin sends
    /// [`Pictures`]. It has to be able to do that: if the window cannot take the view, `open` is
    /// called again, without the flag, and replaces what was before.
    ///
    /// The client puts the view into its window, and from then on decides about its place and
    /// size. The plugin fits the picture into it, keeps its proportions, and leaves the rest
    /// black. The view has to exist until `open` is dropped or called again, so keep it there.
    /// That may happen on any thread.
    pub fn new(mut open: impl FnMut(bool, Pictures) -> Result<*mut c_void, String> + Send + 'static) -> Self {
        // This is compiled into the plugin, and only there its panics can be caught.
        let open = move |native, pictures| {
            let opened = catch_unwind(AssertUnwindSafe(|| open(native, pictures)));
            opened.unwrap_or_else(|_| Err("паника в плагине".into()))
        };
        Self(Arc::new(Mutex::new(Box::new(open))))
    }

    /// For the client, on the main thread. Without a view, the plugin sends pictures.
    pub fn open(&self, native: bool, pictures: Pictures) -> Result<Option<NonNull<c_void>>, String> {
        let mut open = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        open(native, pictures).map(|view| NonNull::new(view).filter(|_| native))
    }

    /// The same for all clones, and different for all others that exist.
    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.0).addr()
    }
}

impl PartialEq for Surface {
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl std::fmt::Debug for Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Surface")
    }
}

/// Rows of 8-bit BGRA without gaps.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Takes the pictures of a [`Surface`] that has no view, from any thread. Older ones are
/// dropped if they come too fast.
#[derive(Clone)]
pub struct Pictures(Events<Picture>);

impl Pictures {
    /// For the client, and for tests.
    pub fn new(events: Events<Picture>) -> Self {
        Self(events)
    }

    /// Rows of `stride` bytes, 8-bit BGRA.
    pub fn send(&self, width: u32, height: u32, stride: u32, data: &[u8]) {
        let (row, stride) = (width as usize * 4, stride as usize);
        if row == 0 || height == 0 || stride < row {
            return eprintln!("skipping a picture of an impossible size");
        }
        let rows = &data[..stride * height as usize];
        let data =
            if stride == row { rows.to_vec() } else { rows.chunks(stride).flat_map(|r| &r[..row]).copied().collect() };
        self.0.send(Picture { width, height, data });
    }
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

/// Fills what it is in, which has to have a size.
pub fn surface(surface: Surface) -> View {
    What::Surface(surface).into()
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
    param_named(param.id, param.name, value, param.control)
}

/// Like [`param`], resolving `param.name` through `catalog`.
pub fn param_with(param: &Param, value: f32, catalog: &Catalog) -> View {
    param_named(param.id, catalog.t(param.name), value, param.control)
}

fn param_named(id: &str, name: &str, value: f32, c: Control) -> View {
    let control = control(id, value, c);
    match c {
        Control::Choice { .. } => column([text(name), control]),
        _ => row([text(name).cut().grow(), control]),
    }
    .text_size(12.0)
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

/// Interactive node graph editor. Reports user actions via [`Input::Graph`].
pub fn graph(id: impl Into<String>, graph: Graph) -> View {
    View::from(What::Graph(graph)).id(id)
}

/// A title with something below it.
pub fn section(title: impl Into<String>, children: impl IntoIterator<Item = View>) -> View {
    let title = text(title).text_size(12.0).bold().color(Color::Faint);
    column(std::iter::once(title).chain(children))
}

// Optional style properties all have the same builder method.
macro_rules! style_properties {
    ($($(#[$doc:meta])* $name:ident: $ty:ty),* $(,)?) => {$(
        $(#[$doc])*
        pub fn $name(mut self, value: $ty) -> Self {
            self.style.$name = value.into();
            self
        }
    )*};
}

macro_rules! style_flags {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {$(
        $(#[$doc])*
        pub fn $name(mut self) -> Self {
            self.style.$name = true;
            self
        }
    )*};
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

    style_properties! {
        width: f32,
        height: f32,
        min_height: f32,
        max_width: f32,
        max_height: f32,
        /// Of the children, across the direction of the row or column.
        align: Align,
        /// Of the children, along the direction.
        justify: Align,
        background: Color,
        /// Of text and icons in it.
        color: Color,
        border: Color,
        /// Of icons, too.
        text_size: f32,
        opacity: f32,
        /// Between the children.
        gap: f32,
        radius: f32,
    }

    style_flags! {
        /// Takes the room that is left in the row or column.
        grow,
        /// What does not fit can be scrolled to. Needs a height, or to [grow](Self::grow).
        scroll,
        bold,
        /// Keeps text on one line, and cuts it where the room ends.
        cut,
    }

    pub fn padding(self, all: f32) -> Self {
        self.paddings(all, all)
    }

    pub fn paddings(mut self, sides: f32, ends: f32) -> Self {
        self.style.padding = (sides, ends);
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
        if let What::Graph(graph) = &self.what {
            for card in &graph.cards {
                card.body.iter().for_each(|b| b.walk(visit));
            }
        }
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
