//! The nodes in the sound settings: what the page remembers and what the user does. The
//! rules of the graph are in [`sleep_media_audio::graph`], the pictures in [`view`].

mod view;

use gpui::ScrollHandle;
#[cfg(debug_assertions)]
use gpui::{point, px};
use sleep_media_audio::graph::{Slot, Wire};
use sleep_media_audio::{Check, Meters, Readings};
use sleep_node_editor::Change;

use super::{AppView, Center, Stage, Tab};
use crate::backend::Command;

type Cx<'a> = gpui::Context<'a, AppView>;

/// What this page keeps between two pictures.
#[derive(Default)]
pub struct NodesPage {
    pub check: Option<Check>,
    /// What the engine has been told.
    told: (bool, Option<Check>),
    readings: Readings,
    /// Whose settings are open.
    selected: Option<String>,
    pub scroll: ScrollHandle,
    sheet: ScrollHandle,
}

impl NodesPage {
    /// For scripts.
    #[cfg(debug_assertions)]
    pub fn slide(&self, x: f32) {
        self.sheet.set_offset(point(px(-x), px(0.0)));
    }

    /// For scripts: how the page and the nodes are scrolled.
    #[cfg(debug_assertions)]
    pub fn offsets(&self) -> [ScrollHandle; 2] {
        [self.scroll.clone(), self.sheet.clone()]
    }

    pub fn metered(&mut self, meters: Meters) {
        // One that was on its way when the page was closed.
        if self.told.0 {
            self.readings.insert(meters);
        }
    }
}

impl AppView {
    /// Meters cost a little, so they run only while somebody sees them. A check ends
    /// with the page, or the user would stay unheard without knowing why.
    pub(super) fn look_at_nodes(&mut self) {
        let seen = self.stage == Stage::Main && self.center == Center::Settings && self.tab == Tab::Sound;
        if !seen {
            self.nodes.check = None;
            self.nodes.readings.clear();
        }
        let wanted = (seen, self.nodes.check);
        if self.nodes.told != wanted {
            self.nodes.told = wanted;
            self.backend.send(Command::Look { metered: seen, check: self.nodes.check });
        }
    }

    fn change_nodes(&mut self, change: &Change, cx: &mut Cx) {
        match change {
            Change::Connect(wire) => self.connect(wire.clone(), cx),
            Change::Disconnect(wire) => self.disconnect(wire),
            Change::Add { kind, into } => self.add_node(kind, into.as_ref()),
            Change::Put { node, into } => self.put_node(node, into),
            Change::Remove(node) => self.remove_node(node),
            Change::Select(node) => self.select_node(node),
        }
        cx.notify();
    }

    /// Without a wire the user has yet to connect it.
    pub(super) fn add_node(&mut self, kind: &str, wire: Option<&Wire>) {
        let graph = &mut self.settings.sound;
        let id = graph.add(kind);
        match wire {
            Some(wire) => graph.put_into(&id, wire),
            None if graph.slot(&id).and_then(Slot::extension).is_some_and(|e| e.inputs.is_empty()) => graph.bring(&id),
            None => {}
        }
        self.save_settings();
    }

    pub(super) fn select_node(&mut self, id: &str) {
        let open = self.nodes.selected.as_deref() == Some(id);
        self.nodes.selected = (!open).then(|| id.to_owned());
    }

    pub(super) fn connect(&mut self, wire: Wire, cx: &mut Cx) {
        match self.settings.sound.connect(wire) {
            Ok(()) => self.save_settings(),
            Err(e) => self.notify(e.into(), cx),
        }
    }

    pub(super) fn disconnect(&mut self, wire: &Wire) {
        self.settings.sound.disconnect(wire);
        self.save_settings();
    }

    pub(super) fn put_node(&mut self, id: &str, wire: &Wire) {
        self.settings.sound.put_into(id, wire);
        self.save_settings();
    }

    pub(super) fn remove_node(&mut self, id: &str) {
        self.settings.sound.remove(id);
        self.nodes.selected.take_if(|s| s == id);
        self.save_settings();
    }

    pub(super) fn set_value(&mut self, id: &str, param: &str, value: f32) {
        let Some(slot) = self.settings.sound.slot_mut(id) else { return };
        let Some(extension) = slot.extension() else { return };
        let Some(param) = extension.params.iter().find(|p| p.id == param) else { return };
        slot.values.insert(param.id.into(), param.repair(Some(value)));
        self.save_settings();
    }
}
