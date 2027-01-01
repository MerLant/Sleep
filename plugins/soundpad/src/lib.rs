//! Soundpad: plays the user's sound files to everybody in the room.

mod clip;
mod files;
mod page;
mod player;

use crate::page::Page;

sleep_plugin::export!(|client| Ok(Box::new(Page::new(client))));
