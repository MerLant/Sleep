//! What the adapters from Rust traits to the C interface have in common.

use std::ffi::{c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, PoisonError, RwLock};

/// Runs a plugin's code. `None` after an error, which `error` then describes.
///
/// # Safety
/// `error` must be null or have room for `size` bytes.
pub unsafe fn guard<T>(error: *mut c_char, size: u32, f: impl FnOnce() -> Result<T, String>) -> Option<T> {
    // A panic must not cross the C boundary: it would abort the client.
    match catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| Err("паника в плагине".into())) {
        Ok(value) => Some(value),
        Err(e) => {
            // SAFETY: guaranteed by the caller.
            unsafe { report(&e, error, size) };
            None
        }
    }
}

/// How C functions tell whether they have failed.
pub fn code(done: Option<()>) -> i32 {
    i32::from(done.is_none())
}

/// Writes a message, cut at a character boundary, into the caller's buffer.
///
/// # Safety
/// `error` must be null or have room for `size` bytes.
unsafe fn report(message: &str, error: *mut c_char, size: u32) {
    if error.is_null() || size == 0 {
        return;
    }
    let mut end = message.len().min(size as usize - 1);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    // SAFETY: `end` + 1 bytes fit, as the caller guarantees.
    unsafe {
        std::ptr::copy_nonoverlapping(message.as_ptr(), error.cast(), end);
        *error.add(end) = 0;
    }
}

/// The client's functions, which a plugin may call from any thread until the
/// gate is closed.
pub struct Gate<E>(Arc<RwLock<Option<E>>>);

// SAFETY: the interface allows calls from any thread.
unsafe impl<E> Send for Gate<E> {}
unsafe impl<E> Sync for Gate<E> {}

impl<E> Clone for Gate<E> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<E> Gate<E> {
    pub fn new(events: E) -> Self {
        Self(Arc::new(RwLock::new(Some(events))))
    }

    /// Does nothing once the gate is closed.
    pub fn call(&self, f: impl FnOnce(&E)) {
        if let Some(events) = &*self.0.read().unwrap_or_else(PoisonError::into_inner) {
            f(events);
        }
    }

    /// Waits for a call that is being made; whatever comes later is dropped.
    fn close(&self) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// Something of a plugin's that the client holds by a pointer, with the
/// client's functions it calls, if any.
pub struct Running<T: ?Sized, E = ()> {
    inner: Option<Box<T>>,
    gate: Gate<E>,
}

impl<T: ?Sized, E> Running<T, E> {
    /// Null after an error.
    ///
    /// # Safety
    /// As for [`guard`].
    pub unsafe fn open(
        gate: Gate<E>,
        error: *mut c_char,
        size: u32,
        open: impl FnOnce() -> Result<Box<T>, String>,
    ) -> *mut c_void {
        // SAFETY: guaranteed by the caller.
        match unsafe { guard(error, size, open) } {
            Some(inner) => Box::into_raw(Box::new(Self { inner: Some(inner), gate })).cast(),
            None => {
                gate.close();
                std::ptr::null_mut()
            }
        }
    }

    /// # Safety
    /// `this` must come from `open`, and not be in use; `error` as for [`guard`].
    pub unsafe fn call(
        this: *mut c_void,
        error: *mut c_char,
        size: u32,
        call: impl FnOnce(&mut T) -> Result<(), String>,
    ) -> i32 {
        // SAFETY: guaranteed by the caller.
        unsafe {
            let this = &mut *this.cast::<Self>();
            code(guard(error, size, || call(this.inner.as_mut().ok_or("уже закрыто")?)))
        }
    }

    /// For functions that cannot fail.
    ///
    /// # Safety
    /// `this` must come from `open`, and not be in use.
    pub unsafe fn tell(this: *mut c_void, call: impl FnOnce(&mut T)) {
        // SAFETY: guaranteed by the caller; no message is written.
        unsafe {
            Self::call(this, std::ptr::null_mut(), 0, |inner| {
                call(inner);
                Ok(())
            });
        }
    }

    /// # Safety
    /// `this` must be null, or come from `open` and stay open for `'a`.
    pub unsafe fn get<'a>(this: *mut c_void) -> Option<&'a T>
    where
        E: 'a,
    {
        // SAFETY: guaranteed by the caller.
        unsafe { this.cast::<Self>().as_ref() }?.inner.as_deref()
    }

    /// # Safety
    /// `this` must come from `open`, and not be used again.
    pub unsafe fn close(this: *mut c_void) {
        // SAFETY: guaranteed by the caller.
        let mut this = unsafe { Box::from_raw(this.cast::<Self>()) };
        this.gate.close();
        // SAFETY: no message is written.
        unsafe {
            guard(std::ptr::null_mut(), 0, || {
                drop(this.inner.take());
                Ok(())
            });
        }
    }
}
