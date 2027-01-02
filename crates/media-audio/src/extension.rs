//! Every node the user can wire up. All of them come from plugins.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, RwLock};

use sleep_plugin::sound::{Control, Kind, MAX_PORTS, Node, Source};

/// Parameter values by id. Missing ones take their defaults; a switch is 0 or 1.
pub type Values = BTreeMap<String, f32>;

type Create = dyn Fn(&'static Kind, Source) -> Result<Box<dyn Node>, String> + Send + Sync;

pub struct Extension {
    kind: &'static Kind,
    /// Folder name of the plugin it came from.
    pub plugin: &'static str,
    create: Arc<Create>,
}

impl Deref for Extension {
    type Target = Kind;

    fn deref(&self) -> &Kind {
        self.kind
    }
}

/// They stay loaded until the client exits.
static ALL: RwLock<Vec<&'static Extension>> = RwLock::new(vec![]);

pub fn extensions() -> Vec<&'static Extension> {
    ALL.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn check(kind: &Kind) -> Result<(), String> {
    if kind.inputs.len().max(kind.outputs.len()) > MAX_PORTS || (kind.inputs.is_empty() && kind.outputs.is_empty()) {
        return Err("плагин неверно указал число входов и выходов".into());
    }
    let usable = |control| match control {
        Control::Switch | Control::Choice { .. } => true,
        Control::Range { min, max, step, .. } => min < max && step > 0.0,
    };
    if !kind.params.iter().all(|p| usable(p.control)) {
        return Err("плагин неверно описал параметр".into());
    }
    let id = kind.id;
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-';
    if id.is_empty() || !id.bytes().all(plain) {
        return Err(format!("у плагина неверный id «{id}»"));
    }
    Ok(())
}

/// Adds the nodes that a plugin offers, to be made with `create`; what that makes must not
/// panic. All of them or none. Those that are there already stay as they are.
pub fn add_nodes(
    plugin: &'static str,
    kinds: &'static [Kind],
    create: impl Fn(&'static Kind, Source) -> Result<Box<dyn Node>, String> + Send + Sync + 'static,
) -> Result<(), String> {
    let create: Arc<Create> = Arc::new(create);
    let mut all = ALL.write().unwrap_or_else(|e| e.into_inner());
    let mut new: Vec<&'static Extension> = vec![];
    for kind in kinds {
        check(kind)?;
        match all.iter().chain(&new).find(|e| e.id == kind.id) {
            Some(known) if known.plugin == plugin => continue,
            Some(_) => return Err(format!("id «{}» уже занят", kind.id)),
            None => {}
        }
        new.push(Box::leak(Box::new(Extension { kind, plugin, create: create.clone() })));
    }
    all.extend(new);
    Ok(())
}

impl Extension {
    pub fn find(id: &str) -> Option<&'static Self> {
        ALL.read().unwrap_or_else(|e| e.into_inner()).iter().copied().find(|e| e.id == id)
    }

    /// Every parameter's value in declared order.
    pub fn values(&self, values: &Values) -> Vec<f32> {
        self.params.iter().map(|p| p.repair(values.get(p.id).copied())).collect()
    }

    pub(crate) fn create(&self, source: Source) -> Result<Box<dyn Node>, String> {
        (self.create)(self.kind, source)
    }
}
