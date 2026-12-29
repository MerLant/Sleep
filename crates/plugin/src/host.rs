//! What the client's loaders of C interfaces have in common.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

/// File name of the library in a plugin's folder.
pub const PLUGIN_FILE: &str = if cfg!(target_os = "macos") {
    "plugin.dylib"
} else if cfg!(windows) {
    "plugin.dll"
} else {
    "plugin.so"
};

/// Calls a function that takes a buffer for a message last, and says with its
/// result whether it has failed.
fn attempt<R>(f: impl FnOnce(*mut c_char, u32) -> R, failed: impl FnOnce(&R) -> bool) -> Result<R, String> {
    let mut error = [0u8; 512];
    let result = f(error.as_mut_ptr().cast(), error.len() as u32);
    if !failed(&result) {
        return Ok(result);
    }
    let text = CStr::from_bytes_until_nul(&error).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
    Err(if text.is_empty() { "ошибка без описания".into() } else { text })
}

/// For functions that return 0, or anything else after an error.
pub fn call(f: impl FnOnce(*mut c_char, u32) -> i32) -> Result<(), String> {
    attempt(f, |code| *code != 0).map(drop)
}

/// For functions that return something, or null after an error.
pub fn open(f: impl FnOnce(*mut c_char, u32) -> *mut c_void) -> Result<*mut c_void, String> {
    attempt(f, |opened| opened.is_null())
}

type Listener<E> = Mutex<Box<dyn FnMut(E) + Send>>;

/// What a plugin calls, from any of its threads. Must live until the plugin has
/// closed whatever it was given to.
pub struct Callback<E>(*mut Listener<E>);

// SAFETY: the function is `Send`, and behind a mutex.
unsafe impl<E> Send for Callback<E> {}

impl<E> Callback<E> {
    pub fn new(f: impl FnMut(E) + Send + 'static) -> Self {
        Self(Box::into_raw(Box::new(Mutex::new(Box::new(f)))))
    }

    /// For the plugin, which passes it back.
    pub fn context(&self) -> *mut c_void {
        self.0.cast()
    }

    /// # Safety
    /// `context` must be that of a live `Callback<E>`, with this very `E`.
    pub unsafe fn send(context: *mut c_void, event: E) {
        // SAFETY: guaranteed by the caller.
        let listener = unsafe { &*context.cast::<Listener<E>>() };
        (listener.lock().unwrap_or_else(PoisonError::into_inner))(event);
    }
}

impl<E> Drop for Callback<E> {
    fn drop(&mut self) {
        // SAFETY: made in `new`; the plugin does not call any more.
        drop(unsafe { Box::from_raw(self.0) });
    }
}

pub fn check_version(version: u32) -> Result<(), String> {
    if version == crate::raw::ABI_VERSION {
        return Ok(());
    }
    Err(format!("плагин собран для версии {version} интерфейса, а нужна {}", crate::raw::ABI_VERSION))
}

pub fn c_path(path: &Path) -> Result<CString, String> {
    path.to_str().and_then(|p| CString::new(p).ok()).ok_or_else(|| "непонятный путь".into())
}

/// # Safety
/// `data` must be null or point to `count` values that live forever.
pub unsafe fn slice<T>(data: *const T, count: u32) -> &'static [T] {
    if data.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(data, count as usize) } }
}

/// # Safety
/// `data` must be null or a C string that lives forever.
pub unsafe fn text(data: *const c_char) -> Result<&'static str, String> {
    if data.is_null() {
        return Ok("");
    }
    unsafe { CStr::from_ptr(data) }.to_str().map_err(|_| "описание плагина не в UTF-8".into())
}
