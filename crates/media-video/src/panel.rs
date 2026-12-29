//! Where the user chooses what to show: the client's side of
//! [`sleep_plugin::panel`].

use std::sync::mpsc::{Sender, channel};

use sleep_plugin::events::Listener as Events;
use sleep_plugin::loader::{InUse, Plugin, loaded};
use sleep_plugin::panel::Values;
use sleep_plugin::ui::{Input, View};
use sleep_plugin::video::{Request, Sharing};

use crate::{Listener, Sounds};

/// A plugin that can show the user's screen.
#[derive(Clone, Copy)]
pub struct Sharer {
    plugin: &'static Plugin,
    sharing: Sharing,
}

/// What the user has chosen, ready to be [shown](crate::Share).
#[derive(Clone)]
pub struct Stream {
    pub(crate) plugin: &'static Plugin,
    pub(crate) sharing: Sharing,
    pub request: Request,
    /// What is heard with it at first.
    pub sounds: Sounds,
}

impl Stream {
    pub fn new(plugin: &'static Plugin, request: Request, sounds: Sounds) -> Option<Self> {
        Some(Self { plugin, sharing: plugin.exports.video?.sharing?, request, sounds })
    }

    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        &self.plugin.folder
    }

    /// Captures the sound that goes with it.
    pub fn listener(&self) -> Option<Listener> {
        Listener::of(self.plugin)
    }
}

pub enum PanelEvent {
    /// How it looks now, what would be shown and heard, and what is to be remembered.
    Shown { views: Vec<View>, stream: Option<Stream>, sounds: Sounds, values: Values },
    /// It is of no use any more.
    Failed(String),
}

impl Sharer {
    /// Those of these plugins, given by folder, that can show a screen.
    pub fn all(folders: &[String]) -> Vec<Self> {
        loaded(folders).into_iter().filter_map(Self::of).collect()
    }

    pub fn of(plugin: &'static Plugin) -> Option<Self> {
        Some(Self { plugin, sharing: plugin.exports.video?.sharing? })
    }

    /// Folder name of the plugin.
    pub fn plugin(self) -> &'static str {
        &self.plugin.folder
    }

    /// Returns at once. `on_event` runs on a thread of the panel, first when it is
    /// ready, and then after every input.
    /// `shown` is what the plugin shows already.
    pub fn open(
        self,
        values: Values,
        shown: Option<Request>,
        on_event: impl FnMut(PanelEvent) + Send + 'static,
    ) -> Panel {
        let listener = Events::new(on_event);
        let events = listener.events();
        let (inputs, inbox) = channel::<(String, Input)>();
        let Self { plugin, sharing } = self;
        let work = move || {
            let _in_use = InUse::new(&plugin.folder);
            let mut panel = match plugin.run(|| (sharing.panel)(&values, shown.as_ref())) {
                Ok(panel) => panel,
                Err(e) => return events.send(PanelEvent::Failed(e)),
            };
            loop {
                let shown = plugin.run(|| {
                    let sounds = panel.sounds();
                    let stream = panel.request().and_then(|request| Stream::new(plugin, request, sounds.clone()));
                    Ok(PanelEvent::Shown { views: panel.view(), stream, sounds, values: panel.values() })
                });
                let failed = shown.is_err();
                events.send(shown.unwrap_or_else(PanelEvent::Failed));
                let Some((id, input)) = inbox.recv().ok().filter(|_| !failed) else { break };
                if let Err(e) = plugin.run(|| {
                    panel.input(&id, input);
                    Ok(())
                }) {
                    events.send(PanelEvent::Failed(e));
                    break;
                }
            }
            plugin.tell(|| drop(panel));
        };
        if let Err(e) = std::thread::Builder::new().name("panel".into()).spawn(work) {
            listener.events().send(PanelEvent::Failed(e.to_string()));
        }
        Panel { plugin, inputs, _listener: listener }
    }
}

/// Dropping it closes the panel, without waiting for a plugin that is busy.
pub struct Panel {
    plugin: &'static Plugin,
    inputs: Sender<(String, Input)>,
    _listener: Events<PanelEvent>,
}

impl Panel {
    /// Folder name of the plugin.
    pub fn plugin(&self) -> &'static str {
        &self.plugin.folder
    }

    pub fn input(&self, id: impl Into<String>, input: Input) {
        let _ = self.inputs.send((id.into(), input));
    }
}
