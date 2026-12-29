//! What the client's loaders of C interfaces have in common.

use std::ffi::{CStr, CString, c_char};
use std::path::Path;

/// File name of the library in a plugin's folder.
pub const PLUGIN_FILE: &str = if cfg!(target_os = "macos") {
    "plugin.dylib"
} else if cfg!(windows) {
    "plugin.dll"
} else {
    "plugin.so"
};

/// Where a plugin writes why it failed.
pub struct ErrorBuffer([u8; 512]);

impl Default for ErrorBuffer {
    fn default() -> Self {
        Self([0; 512])
    }
}

impl ErrorBuffer {
    pub fn pointer(&mut self) -> *mut c_char {
        self.0.as_mut_ptr().cast()
    }

    pub fn size(&self) -> u32 {
        self.0.len() as u32
    }

    pub fn message(&self) -> String {
        let text = CStr::from_bytes_until_nul(&self.0).map(|c| c.to_string_lossy().into_owned()).unwrap_or_default();
        if text.is_empty() { "ошибка без описания".into() } else { text }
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
