//! What the user has chosen. Where it is kept is up to the program; it is changed only by
//! methods of [`Client`](crate::Client), which keep it and make use of it at once.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub server: String,
    pub username: String,
    /// Interface language tag (e.g. `"en"`, `"ru"`).
    pub locale: String,
    /// Folders of the plugins the user allows to run.
    pub plugins: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: "http://localhost:8080".into(),
            username: String::new(),
            locale: sleep_i18n::DEFAULT_LOCALE.into(),
            plugins: vec![],
        }
    }
}
