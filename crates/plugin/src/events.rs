//! How a plugin tells the client something, from any of its threads.

use std::sync::{Arc, Mutex, PoisonError};

type Callback<E> = Box<dyn FnMut(E) + Send>;

/// The plugin's end. Silent once the [`Listener`] is gone.
pub struct Events<E>(Arc<Mutex<Option<Callback<E>>>>);

impl<E> Clone for Events<E> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E> Events<E> {
    pub(crate) fn new(callback: Option<Callback<E>>) -> Self {
        Self(Arc::new(Mutex::new(callback)))
    }

    pub(crate) fn replace(&self, callback: Option<Callback<E>>) {
        // Release the lock before dropping the old callback.
        let old = std::mem::replace(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner), callback);
        drop(old);
    }

    pub fn send(&self, event: E) {
        if let Some(callback) = &mut *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            callback(event);
        }
    }

    /// Whether the [`Listener`] is still there.
    pub fn is_heard(&self) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).is_some()
    }
}

/// Clones are equal, all others differ.
impl<E> PartialEq for Events<E> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl<E> std::fmt::Debug for Events<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Events")
    }
}

/// The client's end. Dropping it waits for a call that is being made; whatever
/// comes later is ignored.
pub struct Listener<E>(Events<E>);

impl<E> Listener<E> {
    pub fn new(callback: impl FnMut(E) + Send + 'static) -> Self {
        Self(Events::new(Some(Box::new(callback))))
    }

    pub fn events(&self) -> Events<E> {
        self.0.clone()
    }
}

impl<E> Drop for Listener<E> {
    fn drop(&mut self) {
        self.0.replace(None);
    }
}
