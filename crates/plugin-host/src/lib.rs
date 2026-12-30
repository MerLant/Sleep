//! The only crate of the client that opens plugins and runs their code. All it hands out can
//! be used like something of the client's own: a panic in a plugin becomes an error, and
//! what comes from a plugin that is off is ignored.
//!
//! It knows how to run a plugin, but neither what the client does with what it gets nor
//! any plugin in particular.

pub mod host;
pub mod loader;
pub mod nodes;
pub mod viewer;
