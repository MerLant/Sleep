//! What a plugin's library exports.
//!
//! Client and plugin use each other's Rust types directly, which works only if
//! they were built alike: see `build.rs`. Each of them has a standard library of
//! its own, though. Memory may be freed by the other side, as both use the
//! system's allocator, so neither may set a `#[global_allocator]`. A panic can be
//! caught only on the side it comes from, which is what [`Exports::guard`] is for.

use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::Plugin;
use crate::sound::Sound;
use crate::ui;
use crate::video::Video;

/// Identifies the compiler and the source of this crate.
pub const BUILD: [u8; 16] = *env!("SLEEP_PLUGIN_BUILD").as_bytes().as_array().unwrap();

/// The symbol [`export!`](crate::export) defines.
pub const SYMBOL: &str = "SLEEP_PLUGIN";

/// The only thing with a fixed layout: `build` must be readable in any plugin.
/// Unless it is [`BUILD`], `exports` must not be touched.
#[repr(C)]
pub struct Header {
    pub build: [u8; 16],
    pub exports: &'static Exports,
}

/// Everything a plugin offers; see [`export!`](crate::export).
#[derive(Clone, Copy)]
pub struct Exports {
    pub nodes: &'static [Plugin],
    pub video: Option<Video>,
    pub sound: Option<Sound>,
    /// What it draws in the window.
    pub ui: Option<ui::Open>,
    /// Runs the closure with the plugin's own standard library, and returns
    /// whether it got to its end. Not for plugins to set.
    pub guard: fn(&mut dyn FnMut()) -> bool,
}

impl Exports {
    pub const NONE: Self = Self { nodes: &[], video: None, sound: None, ui: None, guard };
}

fn guard(f: &mut dyn FnMut()) -> bool {
    catch_unwind(AssertUnwindSafe(f)).is_ok()
}

/// Makes a `cdylib` a plugin. Takes the fields of
/// [`Exports`](crate::export::Exports) it has something for:
///
/// ```
/// sleep_plugin::export! {
///     nodes: &[],
///     video: None,
/// }
/// ```
#[macro_export]
macro_rules! export {
    ($($field:ident: $value:expr),+ $(,)?) => {
        #[unsafe(no_mangle)]
        pub static SLEEP_PLUGIN: $crate::export::Header = $crate::export::Header {
            build: $crate::export::BUILD,
            exports: &$crate::export::Exports { $($field: $value,)+ ..$crate::export::Exports::NONE },
        };
    };
}
