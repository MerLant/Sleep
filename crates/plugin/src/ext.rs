//! Generic cross-plugin extension registry.
//!
//! Plugins live in separate dynamic libraries with independent copies of `std`, so
//! `std::any::TypeId` cannot be relied upon across plugins. Instead, plugins that share a
//! contract crate (such as `audio-common`) agree on a `topic` name and a 16-byte `schema`
//! hash. Values are boxed and dropped in their owning plugin's standard library with panics
//! caught.

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::Client;
use crate::events::{Events, Listener};

/// See [`Client::ext`].
pub struct Ext<'a>(pub(crate) &'a Client);

pub enum Action {
    Provide { id: u64, topic: &'static str, schema: [u8; 16], data: Arc<Erased> },
    Withdraw(u64),
    Watch { topic: &'static str, schema: [u8; 16], listener: Events<Vec<Entry>> },
}

/// Type-erased value owned by the plugin that created it.
pub struct Erased {
    ptr: *mut c_void,
    drop_fn: fn(*mut c_void),
}

// SAFETY: `Erased::new` requires `T: Send + Sync + 'static`.
unsafe impl Send for Erased {}
unsafe impl Sync for Erased {}

impl Erased {
    /// Boxes `value` in the calling plugin's allocator; dropping it runs inside `catch_unwind`.
    pub fn new<T: Send + Sync + 'static>(value: T) -> Self {
        fn drop_box<T>(ptr: *mut c_void) {
            let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
                drop(Box::from_raw(ptr.cast::<T>()));
            }));
        }
        Self { ptr: Box::into_raw(Box::new(value)).cast(), drop_fn: drop_box::<T> }
    }

    /// Borrows the underlying value.
    ///
    /// # Safety
    /// `T` must be the exact type passed to [`Erased::new`] from a plugin built with the same
    /// compiler and matching `schema`.
    pub unsafe fn downcast_ref<T>(&self) -> &T {
        unsafe { &*self.ptr.cast::<T>() }
    }
}

impl Drop for Erased {
    fn drop(&mut self) {
        (self.drop_fn)(self.ptr);
    }
}

/// One active extension entry provided by a running plugin.
#[derive(Clone)]
pub struct Entry {
    /// Folder name of the plugin that provided this entry.
    pub plugin: String,
    pub data: Arc<Erased>,
}

/// Keeps an extension registered until dropped (or until the plugin stops).
pub struct Provided {
    id: u64,
    client: Client,
}

impl Drop for Provided {
    fn drop(&mut self) {
        self.client.send_ext(Action::Withdraw(self.id));
    }
}

/// Keeps watching a topic until dropped.
pub type Watching = Listener<Vec<Entry>>;

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Relaxed)
}

impl Ext<'_> {
    /// Registers an extension under `topic` and `schema` until the returned handle is dropped.
    #[must_use]
    pub fn provide<T: Send + Sync + 'static>(&self, topic: &'static str, schema: [u8; 16], value: T) -> Provided {
        let id = next_id();
        self.0.send_ext(Action::Provide { id, topic, schema, data: Arc::new(Erased::new(value)) });
        Provided { id, client: self.0.clone() }
    }

    /// Calls `on_change` immediately with all current entries matching `(topic, schema)`, and
    /// again whenever an entry is added or removed.
    #[must_use]
    pub fn watch(
        &self,
        topic: &'static str,
        schema: [u8; 16],
        mut on_change: impl FnMut(Vec<Entry>) + Send + 'static,
    ) -> Watching {
        let listener = Listener::new(move |entries| {
            let _ = catch_unwind(AssertUnwindSafe(|| on_change(entries)));
        });
        self.0.send_ext(Action::Watch { topic, schema, listener: listener.events() });
        listener
    }
}
