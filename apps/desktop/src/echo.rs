//! Values that the user and a plugin change at the same time.

use std::collections::VecDeque;

/// What a plugin says about a value that the user is changing arrives late. It must
/// not undo what the user has done in the meantime.
pub struct Echo<T> {
    /// What the plugin has said last.
    said: T,
    /// What it has been told since.
    sent: VecDeque<T>,
}

impl<T: Clone + PartialEq> Echo<T> {
    pub fn new(said: T) -> Self {
        Self { said, sent: VecDeque::new() }
    }

    /// Whether the user has changed it to this, and the plugin has to know.
    pub fn send(&mut self, value: T) -> bool {
        // It comes from the plugin, or nothing has changed.
        if *self.sent.back().unwrap_or(&self.said) == value {
            return false;
        }
        // A plugin may never answer.
        if self.sent.len() == 256 {
            self.sent.pop_front();
        }
        self.sent.push_back(value);
        true
    }

    /// Whether the plugin wants another value than the user has set.
    pub fn says(&mut self, value: &T) -> bool {
        if *value == self.said {
            return false;
        }
        self.said = value.clone();
        if let Some(i) = self.sent.iter().position(|s| s == value) {
            self.sent.drain(..=i);
            return false;
        }
        self.sent.clear();
        true
    }
}
