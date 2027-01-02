//! Registry of audio node kinds currently offered by running plugins.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use sleep_audio_common::{Control, Kind, MAX_PORTS, Node, NodeOffer, Source};

/// Parameter values by id. Missing ones take their defaults; a switch is 0 or 1.
pub type Values = BTreeMap<String, f32>;

pub struct Extension {
    kind: &'static Kind,
    pub plugin: String,
    directory: PathBuf,
    create: fn(&Kind, &Path, Source) -> Result<Box<dyn Node>, String>,
}

impl Deref for Extension {
    type Target = Kind;

    fn deref(&self) -> &Kind {
        self.kind
    }
}

impl Extension {
    pub fn values(&self, values: &Values) -> Vec<f32> {
        self.params.iter().map(|p| p.repair(values.get(p.id).copied())).collect()
    }

    pub fn create(&self, source: Source) -> Result<Box<dyn Node>, String> {
        (self.create)(self.kind, &self.directory, source)
    }
}

#[derive(Clone, Default)]
pub struct Registry(Arc<RwLock<Vec<Arc<Extension>>>>);

fn check(kind: &Kind) -> Result<(), String> {
    if kind.inputs.len().max(kind.outputs.len()) > MAX_PORTS || (kind.inputs.is_empty() && kind.outputs.is_empty()) {
        return Err("invalid input/output port count".into());
    }
    let usable = |control| match control {
        Control::Switch | Control::Choice { .. } => true,
        Control::Range { min, max, step, .. } => min < max && step > 0.0,
    };
    if !kind.params.iter().all(|p| usable(p.control)) {
        return Err("invalid parameter definition".into());
    }
    let id = kind.id;
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    if id.is_empty() || !id.bytes().all(plain) {
        return Err(format!("invalid node id '{id}'"));
    }
    Ok(())
}

impl Registry {
    pub fn replace(&self, offers: Vec<(String, &NodeOffer)>) {
        let mut next: Vec<Arc<Extension>> = vec![];
        for (plugin, offer) in offers {
            for kind in offer.kinds {
                if check(kind).is_err() || next.iter().any(|e| e.id == kind.id) {
                    continue;
                }
                next.push(Arc::new(Extension {
                    kind,
                    plugin: plugin.clone(),
                    directory: offer.directory.clone(),
                    create: offer.create,
                }));
            }
        }
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = next;
    }

    pub fn all(&self) -> Vec<Arc<Extension>> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn find(&self, id: &str) -> Option<Arc<Extension>> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).iter().find(|e| e.id == id).cloned()
    }
}
