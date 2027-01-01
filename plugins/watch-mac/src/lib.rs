//! Watches what others share on the media engine of a Mac: VideoToolbox and a view of its
//! own. Decoded pictures stay in GPU memory, all the way to the screen. On other systems the
//! plugin is empty.
#![cfg(target_os = "macos")]

mod decoder;
#[path = "../../video-mac/src/toolbox.rs"]
mod toolbox;
mod view;

use sleep_plugin_kit::watching::Watcher;

sleep_plugin::export!(|client| {
    Ok(Box::new(Watcher::new(|native, pictures| Ok(Box::new(decoder::Viewer::new(native, pictures)?)), client)))
});
