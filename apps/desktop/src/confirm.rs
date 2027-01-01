//! What needs a second click.

/// Only one action can be waiting for confirmation.
pub struct Confirm<T>(Option<T>);

impl<T> Default for Confirm<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: PartialEq> Confirm<T> {
    /// Whether the user has been asked about this before. If not, they are now.
    pub fn confirmed(&mut self, action: T) -> bool {
        let confirmed = self.asks(&action);
        self.0 = (!confirmed).then_some(action);
        confirmed
    }

    /// Asks about this, whatever has been waiting.
    pub fn ask(&mut self, action: T) {
        self.0 = Some(action);
    }

    pub fn asks(&self, action: &T) -> bool {
        self.0.as_ref() == Some(action)
    }

    /// What the user is asked about now.
    pub fn waiting(&self) -> Option<&T> {
        self.0.as_ref()
    }

    /// Returns whether anything has been waiting.
    pub fn cancel(&mut self) -> bool {
        self.0.take().is_some()
    }
}
