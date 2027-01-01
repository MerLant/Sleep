//! Watches what others share on any system, through CPU memory: OpenH264 decodes, and the
//! client draws the pictures. Realistic up to about 1080p30.

mod decoder;

use sleep_plugin_kit::watching::Watcher;

sleep_plugin::export!(|client| {
    Ok(Box::new(Watcher::new(|_, pictures| Ok(Box::new(decoder::Viewer::new(pictures)?)), client)))
});
