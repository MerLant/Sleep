//! Our icons (Lucide, see assets/icons/LICENSE), then the component library's.

use std::borrow::Cow;

use gpui::{AssetSource, Result, SharedString};

pub struct Assets;

macro_rules! icons {
    ($($name:literal),+ $(,)?) => {
        fn own(path: &str) -> Option<&'static [u8]> {
            match path {
                $(concat!("icons/", $name, ".svg") => Some(include_bytes!(concat!("../assets/icons/", $name, ".svg"))),)+
                _ => None,
            }
        }
    };
}
icons!(
    "app-window",
    "arrow-down",
    "arrow-up",
    "hash",
    "headphone-off",
    "headphones",
    "link",
    "log-out",
    "mic",
    "mic-off",
    "monitor",
    "monitor-off",
    "monitor-up",
    "moon",
    "mouse-right",
    "music",
    "phone-off",
    "plus",
    "settings",
    "sliders-vertical",
    "square",
    "trash",
    "user-plus",
    "users",
    "volume-2",
    "volume-x",
    "x"
);

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match own(path) {
            Some(bytes) => Ok(Some(Cow::Borrowed(bytes))),
            None => gpui_kit_assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit_assets::Assets.list(path)
    }
}
