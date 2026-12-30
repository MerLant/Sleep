//! All that the client and its plugins know of each other.
//!
//! A plugin is a library with one function, [`Open`], which [`export!`] exports. It gets a
//! [`Client`] and returns a [`Plugin`]. Whatever a plugin wants goes through one of the
//! doors of the client, and each has a module of its own:
//!
//! | Door | What for |
//! | --- | --- |
//! | [`Client::state`] | what the user sees: rooms, people, messages |
//! | [`Client::ui`] | drawing in the window |
//! | [`Client::sound`] | nodes that make, change or hear sound |
//! | [`Client::stream`] | a picture with sound for the room, and showing those of others |
//!
//! The client knows no feature of any plugin. If a plugin lacks something, a door gets
//! something general that others can use as well; the feature itself stays in the plugin.
//!
//! Only what both sides have to agree on belongs here: any change in this crate makes
//! all plugins that exist useless until they are rebuilt. What merely helps to write
//! one is in `sleep-plugin-kit`, and what runs them in `sleep-plugin-host`.

pub mod events;
pub mod export;
pub mod sound;
pub mod state;
pub mod stream;
pub mod ui;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use events::Events;
use state::State;

/// File name of the library in a plugin's folder.
pub const PLUGIN_FILE: &str = if cfg!(target_os = "macos") {
    "plugin.dylib"
} else if cfg!(windows) {
    "plugin.dll"
} else {
    "plugin.so"
};

/// Lives as long as the plugin is switched on, on a thread of its own: everything here
/// may be slow, only the plugin's own elements wait for it. `()` is a plugin that draws
/// nothing.
pub trait Plugin: Send {
    /// Everything there is to show now. Asked anew after every input, whenever the
    /// [state](Client::state) has changed, and after [`Ui::redraw`](ui::Ui::redraw).
    fn view(&mut self) -> Vec<ui::Part> {
        vec![]
    }

    /// `id` is that of the element.
    fn input(&mut self, _id: &str, _input: ui::Input) {}
}

impl Plugin for () {}

/// Called whenever the plugin is switched on, on the same thread as the [`Plugin`]. What
/// it offers can be used once it has returned.
pub type Open = fn(Client) -> Result<Box<dyn Plugin>, String>;

/// The client, as a plugin sees it. Can be used from any thread, and is deaf once the
/// plugin is off.
#[derive(Clone)]
pub struct Client(Arc<Inner>);

struct Inner {
    actions: Events<Action>,
    state: Mutex<Arc<State>>,
    directory: PathBuf,
    data: PathBuf,
}

/// What a plugin asks for, by door.
pub enum Action {
    Ui(ui::Action),
    Sound(sound::Action),
    Stream(stream::Action),
}

impl From<ui::Action> for Action {
    fn from(action: ui::Action) -> Self {
        Self::Ui(action)
    }
}

impl From<sound::Action> for Action {
    fn from(action: sound::Action) -> Self {
        Self::Sound(action)
    }
}

impl From<stream::Action> for Action {
    fn from(action: stream::Action) -> Self {
        Self::Stream(action)
    }
}

impl Client {
    /// For the client, and for tests.
    pub fn new(actions: Events<Action>, directory: PathBuf, data: PathBuf) -> Self {
        Self(Arc::new(Inner { actions, state: Mutex::default(), directory, data }))
    }

    /// For the client, and for tests.
    pub fn set_state(&self, state: Arc<State>) {
        *self.0.state.lock().unwrap_or_else(PoisonError::into_inner) = state;
    }

    fn ask(&self, action: impl Into<Action>) {
        self.0.actions.send(action.into());
    }

    /// What the user sees. Does not change during a call of [`Plugin`].
    pub fn state(&self) -> Arc<State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn ui(&self) -> ui::Ui<'_> {
        ui::Ui(self)
    }

    pub fn sound(&self) -> sound::Sound<'_> {
        sound::Sound(self)
    }

    pub fn stream(&self) -> stream::Stream<'_> {
        stream::Stream(self)
    }

    /// The plugin's folder. An update replaces it.
    pub fn directory(&self) -> &Path {
        &self.0.directory
    }

    /// For the plugin's own files. Stays when the plugin is updated; may not exist yet.
    pub fn data(&self) -> &Path {
        &self.0.data
    }
}
