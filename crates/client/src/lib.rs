//! The client without a window: the connection to the server, voice, what is known of both,
//! and the plugins. A program asks the [`Client`] for things, passes all that is [`Incoming`]
//! through it, and reacts to the [`Update`]s it gets for that. The client owns the settings
//! and the rules, so that programs do not have to repeat them:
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
mod codecs;
pub mod model;
pub mod network;
mod plugins;
pub mod settings;
mod storage;
pub mod voice;

pub use backend::{Command, Incoming, Update};
pub use client::Client;
pub use model::Model;
pub use plugins::{Plugins, Seen};
pub use storage::{Fixed, Storage};
