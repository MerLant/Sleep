//! What the user has chosen. Where it is kept is up to the program; it is changed only by
//! methods of [`Client`](crate::Client), which keep it and make use of it at once.

use serde::{Deserialize, Serialize};
use sleep_media_audio::Extension;
use sleep_media_audio::graph::Graph;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub server: String,
    pub username: String,
    /// Interface language tag (e.g. `"en"`, `"ru"`).
    pub locale: String,
    /// Folders of the plugins the user allows to run.
    pub plugins: Vec<String>,
    /// What happens to all sound.
    pub sound: Graph,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: "http://localhost:8080".into(),
            username: String::new(),
            locale: sleep_i18n::DEFAULT_LOCALE.into(),
            plugins: vec![],
            sound: Graph::default(),
        }
    }
}

impl Settings {
    /// What the backend needs of the settings: how everything sounds on the current server.
    /// The rest of it is up to the backend.
    pub fn audible(&self) -> sleep_media_audio::Settings {
        sleep_media_audio::Settings { graph: self.running(), ..Default::default() }
    }

    /// The extension with this id, if its plugin is loaded and may run.
    pub fn usable(&self, kind: &str) -> Option<&'static Extension> {
        let allowed = |folder: &str| self.plugins.iter().any(|p| p == folder);
        Extension::find(kind).filter(|e| allowed(e.plugin))
    }

    /// What the engine runs: nodes of plugins that are not allowed are off.
    pub fn running(&self) -> Graph {
        let mut graph = self.sound.clone();
        for slot in &mut graph.nodes {
            slot.on &= self.usable(slot.kind()).is_some();
        }
        graph
    }
}
