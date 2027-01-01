//! The client without a window: the connection to the server, voice, what is known of both,
//! and the plugins. A program sends [`Command`]s to the [`Client`], passes all [`Update`]s
//! through it, and reacts to what is left of them:
//!
//! ```no_run
//! # async fn run() -> anyhow::Result<()> {
//! use sleep_client::{Client, Fixed, Update, settings::Settings};
//!
//! let settings = Settings { server: "https://chat.example.org".into(), ..Settings::default() };
//! let storage = Fixed { token: "secret".into(), files: "bot".into() };
//! let (mut client, mut updates) = Client::start(settings, storage)?;
//! while let Some(update) = client.next(&mut updates).await {
//!     if let Update::Notice(text) = update {
//!         println!("{text}");
//!     }
//! }
//! # Ok(())
//! # }
//! ```

pub mod backend;
mod client;
pub mod model;
mod plugins;
pub mod settings;
mod storage;
mod voice;

pub use backend::{Command, Update};
pub use client::Client;
pub use model::Model;
pub use plugins::{Plugins, Seen};
pub use storage::{Fixed, Storage};
