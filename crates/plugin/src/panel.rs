//! What the user sets before their screen is shown. The plugin says what there is
//! to see, as [elements](crate::ui), and what is chosen; the client draws it, with a
//! button to start.
//!
//! Most plugins need the same: `Basics` of `sleep-plugin-kit` has it ready.

use std::collections::BTreeMap;

use crate::sound::Sounds;
use crate::ui::{Input, View};
use crate::video::Request;

/// What a plugin wants to remember, by names of its own.
pub type Values = BTreeMap<String, String>;

/// Lives while the user looks at it, on a thread of its own: everything here may be
/// slow. All of it is asked anew after every input.
pub trait Panel: Send {
    /// One below the other. What [grows](View::grow) takes the room that is left.
    fn view(&self) -> Vec<View>;
    fn input(&mut self, id: &str, input: Input);
    /// What would be shown now. `None` while something is missing.
    fn request(&self) -> Option<Request>;
    /// What would be heard with it. While a screen is shown, a change applies at once.
    fn sounds(&self) -> Sounds {
        Sounds::new()
    }
    /// Kept in the settings, and handed to the next panel.
    fn values(&self) -> Values;
}
