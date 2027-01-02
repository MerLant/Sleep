//! Translation catalog passed from the client to plugins in [`State::catalog`](crate::state::State::catalog).
//!
//! Built-in plugins look up keys from the client's TOML locale registry via
//! [`Catalog::t`] / [`Catalog::tf`] (or [`State::t`](crate::state::State::t) /
//! [`State::tf`](crate::state::State::tf)). Unknown keys are returned as-is, so
//! plain literals from third-party plugins continue to work unchanged.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::Arc;

/// Read-only translation table for the active locale (already merged over `"en"`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Catalog(pub Arc<BTreeMap<String, String>>);

impl Catalog {
    /// Looks up `key`, falling back to `key` itself if absent.
    pub fn t<'a>(&'a self, key: &'a str) -> &'a str {
        self.0.get(key).map(String::as_str).unwrap_or(key)
    }

    /// Looks up `key` and substitutes `{name}` placeholders.
    pub fn tf(&self, key: &str, args: &[(&str, &dyn Display)]) -> String {
        let mut out = self.t(key).to_owned();
        for (name, value) in args {
            let placeholder = format!("{{{name}}}");
            if out.contains(&placeholder) {
                out = out.replace(&placeholder, &value.to_string());
            }
        }
        out
    }
}
