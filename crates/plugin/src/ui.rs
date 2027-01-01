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
use crate::sound::{Control, Param};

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
        self.0.ask(Action::Redraw);
    }

    /// Shows a message for some seconds.
    pub fn notify(&self, text: impl Into<String>) {
        self.0.ask(Action::Notify(text.into()));
    }

    /// Opens one of the plugin's own [pages](Place::Page).
    pub fn open(&self, page: impl Into<String>) {
        self.0.ask(Action::Open(page.into()));
    }

    /// Closes the page, if it is one of the plugin's.
    pub fn close(&self) {
        self.0.ask(Action::Close);
    }

    /// Closes whatever page is open, so that the [stage](Place::Stage) is in sight.
    pub fn show_stage(&self) {
        self.0.ask(Action::ShowStage);
    }

    /// Goes to this room, as if the user had clicked on it: they may be asked first.
    pub fn join(&self, room: i64) {
        self.0.ask(Action::Join(room));
    }

    /// Lets the user choose files. They come as [`Input::Files`] with this id, unless
    /// the user changes their mind.
    pub fn choose_files(&self, id: impl Into<String>, prompt: impl Into<String>) {
        self.0.ask(Action::ChooseFiles { id: id.into(), prompt: prompt.into() });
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
    /// The name of a Lucide icon.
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

// Optional style properties all have the same builder method.
macro_rules! style_properties {
    ($($(#[$doc:meta])* $name:ident: $ty:ty),* $(,)?) => {$(
        $(#[$doc])*
        pub fn $name(mut self, value: $ty) -> Self {
            self.style.$name = Some(value);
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

    pub fn radius(mut self, radius: f32) -> Self {
        self.style.radius = radius;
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

    #[test]
    fn a_surface_has_a_view_or_sends_pictures() {
        let mut view = 1u8;
        let view = std::ptr::from_mut(&mut view).addr();
        let surface = Surface::new(move |_, pictures| {
            // Two rows of one pixel, with a gap after each.
            pictures.send(1, 2, 8, &[1, 2, 3, 4, 0, 0, 0, 0, 5, 6, 7, 8, 0, 0, 0, 0]);
            Ok(view as *mut c_void)
        });
        let (tx, got) = std::sync::mpsc::channel();
        let listener = crate::events::Listener::new(move |p: Picture| drop(tx.send((p.width, p.height, p.data))));
        let pictures = Pictures::new(listener.events());
        assert!(surface.open(true, pictures.clone()).unwrap().is_some());
        assert!(surface.open(false, pictures.clone()).unwrap().is_none());
        assert_eq!(got.recv().unwrap(), (1, 2, vec![1, 2, 3, 4, 5, 6, 7, 8]));
        assert!(surface == surface.clone());

        // Cut off: stopped before anybody reads beyond the end.
        let broken = Surface::new(|_, pictures| {
            pictures.send(1, 2, 8, &[1, 2, 3]);
            Ok(std::ptr::null_mut())
        });
        assert!(broken.open(true, pictures).unwrap_err().contains("паника") && broken != surface);
    }
}
