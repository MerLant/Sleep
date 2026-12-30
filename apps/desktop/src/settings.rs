//! User preferences (TOML) and the login token (system keychain).

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sleep_media_audio::graph::{self, Graph, Port, Slot, Wire};
use sleep_media_audio::{Extension, Gains};
use sleep_protocol::UserId;
use tracing::warn;

const SERVICE: &str = "sleep-desktop";

/// What we hear of a participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Heard {
    Voice,
    /// Clips they play. Of ourselves, those we play and hear.
    Sounds,
    /// The sound of their screen.
    Screen,
}

/// How loud a participant is, in percent. User ids mean something only together
/// with their server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Volumes {
    pub server: String,
    pub user: UserId,
    pub voice: u32,
    pub sounds: u32,
    pub screen: u32,
}

impl Volumes {
    pub const NORMAL: u32 = 100;
    pub const MAX: u32 = 200;

    fn of(&mut self, heard: Heard) -> &mut u32 {
        match heard {
            Heard::Voice => &mut self.voice,
            Heard::Sounds => &mut self.sounds,
            Heard::Screen => &mut self.screen,
        }
    }

    /// Squared: closer to how loudness is perceived. 200 % are 12 dB.
    fn gain(percent: u32) -> f32 {
        (percent.min(Self::MAX) as f32 / Self::NORMAL as f32).powi(2)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub server: String,
    pub username: String,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    /// Folders of the plugins the user allows to run.
    pub plugins: Vec<String>,
    /// The voice is sent while the user speaks. Otherwise always.
    pub only_speech: bool,
    /// What happens to all sound.
    pub sound: Graph,
    /// What came before: a graph for the microphone and one for the voices of others,
    #[serde(skip_serializing)]
    microphone: Option<Graph>,
    #[serde(skip_serializing)]
    speakers: Option<Graph>,
    /// and before that nodes in a row. Read once.
    #[serde(skip_serializing)]
    extensions: Option<Vec<Slot>>,
    #[serde(skip_serializing)]
    voices: Option<Vec<Slot>>,
    /// Of those whose volume has been changed.
    pub volumes: Vec<Volumes>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            server: "http://localhost:8080".into(),
            username: String::new(),
            input_device: None,
            output_device: None,
            plugins: vec![],
            only_speech: true,
            sound: Graph::default(),
            microphone: None,
            speakers: None,
            extensions: None,
            voices: None,
            volumes: vec![],
        }
    }
}

impl Settings {
    /// `SLEEP_PROFILE` keeps several accounts apart on one machine.
    fn profile() -> String {
        std::env::var("SLEEP_PROFILE").unwrap_or_else(|_| "default".into())
    }

    pub fn path() -> Result<PathBuf> {
        let dir = dirs::config_dir().context("no config directory")?;
        Ok(dir.join("sleep").join(format!("{}.toml", Self::profile())))
    }

    /// The nodes are [complete](Self::complete_nodes) only once the plugins are loaded.
    pub fn load() -> Self {
        Self::read()
    }

    /// In percent.
    pub fn volume(&self, user: UserId, heard: Heard) -> u32 {
        let known = self.volumes.iter().find(|v| v.user == user && v.server == self.server);
        known.map_or(Volumes::NORMAL, |v| *v.clone().of(heard)).min(Volumes::MAX)
    }

    pub fn set_volume(&mut self, user: UserId, heard: Heard, percent: u32) {
        let known = self.volumes.iter().position(|v| v.user == user && v.server == self.server);
        let at = known.unwrap_or_else(|| {
            let [voice, sounds, screen] = [Volumes::NORMAL; 3];
            self.volumes.push(Volumes { server: self.server.clone(), user, voice, sounds, screen });
            self.volumes.len() - 1
        });
        *self.volumes[at].of(heard) = percent.min(Volumes::MAX);
    }

    pub fn gain(&self, user: UserId, heard: Heard) -> f32 {
        Volumes::gain(self.volume(user, heard))
    }

    /// For everyone on this server whose volume has been changed.
    pub fn gains(&self) -> HashMap<i64, Gains> {
        let here = self.volumes.iter().filter(|v| v.server == self.server);
        here.map(|v| (v.user.0, Gains { voice: Volumes::gain(v.voice), sounds: Volumes::gain(v.sounds) })).collect()
    }

    /// Adds the nodes that come by themselves, and drops what cannot be.
    pub fn complete_nodes(&mut self) {
        self.move_old_nodes();
        self.sound.complete();
    }

    fn move_old_nodes(&mut self) {
        let row = |slots: Vec<Slot>| {
            let mut graph = Graph { wires: vec![], nodes: vec![] };
            let mut last = "in".to_owned();
            for slot in slots {
                if slot.on && slot.extension().is_some_and(|e| !e.inputs.is_empty()) {
                    graph.wires.push(Wire::between(&last, &slot.id));
                    last.clone_from(&slot.id);
                } else if slot.on {
                    graph.wires.push(Wire::between(&slot.id, graph::SOUNDS));
                }
                graph.nodes.push(slot);
            }
            graph.wires.push(Wire::between(&last, "out"));
            graph
        };
        let mut extensions = self.extensions.take();
        if let Some(gate) = extensions.as_mut().and_then(|e| e.extract_if(.., |s| s.id == "gate").next()) {
            self.only_speech = gate.on;
        }
        let microphone = self.microphone.take().or_else(|| extensions.map(row));
        let speakers = self.speakers.take().or_else(|| self.voices.take().map(row));
        if microphone.is_none() && speakers.is_none() {
            return;
        }
        let part = |old: Option<Graph>, source: &str, end: &str| {
            old.unwrap_or_else(|| {
                let mut usual = Graph::default();
                usual.nodes.retain(|s| usual.wires.iter().any(|w| w.touches(&s.id)));
                let own = usual.after([source]).into_iter().map(str::to_owned).collect::<Vec<_>>();
                usual.wires.retain(|w| own.contains(&w.from.node));
                usual.nodes.retain(|s| own.contains(&s.id));
                for wire in &mut usual.wires {
                    let ends = [(&mut wire.from.node, source, "in"), (&mut wire.to.node, end, "out")];
                    ends.into_iter().filter(|(at, name, _)| *at == name).for_each(|(at, _, old)| *at = old.into());
                }
                usual
            })
        };
        let mut new = part(microphone, graph::MICROPHONE, graph::VOICE);
        for wire in &mut new.wires {
            // Both channels used to be inputs of one end.
            if wire.to == Port::new(graph::VOICE, 1) {
                wire.to = Port::new(graph::SOUNDS, 0);
            }
        }
        // Whether the user hears it used to be a parameter.
        for slot in &mut new.nodes {
            let heard = slot.values.remove("monitor").is_none_or(|v| v != 0.0);
            if heard && slot.on && slot.extension().is_some_and(|e| e.inputs.is_empty()) {
                new.wires.push(Wire::between(&slot.id, graph::SPEAKERS));
            }
        }
        let others = part(speakers, graph::PEOPLE, graph::SPEAKERS);
        let mut names = HashMap::from([
            ("in".to_owned(), graph::PEOPLE.to_owned()),
            ("out".to_owned(), graph::SPEAKERS.to_owned()),
        ]);
        for slot in others.nodes.into_iter().filter(|s| s.on) {
            let id = new.free_id(&slot.id);
            names.insert(slot.id.clone(), id.clone());
            let of = (id != slot.id).then_some(slot.id);
            new.nodes.push(Slot { id, of, ..slot });
        }
        // What was off is not in the graph any more: its neighbours are joined.
        let mut wires = Graph { wires: others.wires, nodes: vec![] };
        let gone: Vec<String> = wires
            .wires
            .iter()
            .flat_map(|w| [&w.from.node, &w.to.node])
            .filter(|n| !names.contains_key(*n))
            .cloned()
            .collect();
        gone.iter().for_each(|node| wires.take_out(node));
        for mut wire in wires.wires {
            for port in [&mut wire.from, &mut wire.to] {
                port.node.clone_from(&names[&port.node]);
            }
            new.wires.push(wire);
        }
        new.wires.push(Wire::between(graph::PEOPLE_SOUNDS, graph::SPEAKERS));
        self.sound = new;
    }

    /// The extension with this id, if its plugin is loaded and may run.
    pub fn usable(&self, kind: &str) -> Option<&'static Extension> {
        let allowed = |folder: &str| self.plugins.iter().any(|p| p == folder);
        Extension::find(kind).filter(|e| e.plugin.is_none_or(allowed))
    }

    /// What the engine runs: nodes of plugins that are not allowed are off.
    pub fn running(&self) -> Graph {
        let mut graph = self.sound.clone();
        for slot in &mut graph.nodes {
            slot.on &= self.usable(slot.kind()).is_some();
        }
        graph
    }

    /// Whether a node runs that plays something to the others.
    pub fn plays_sounds(&self) -> bool {
        let graph = self.running();
        let source = |s: &&Slot| s.on && s.extension().is_some_and(|e| e.inputs.is_empty());
        let sent = |s: &Slot| [graph::VOICE, graph::SOUNDS].iter().any(|end| graph.reaches(&s.id, end));
        graph.nodes.iter().filter(source).any(sent)
    }

    fn read() -> Self {
        let read = || -> Result<Self> { Ok(toml::from_str(&std::fs::read_to_string(Self::path()?)?)?) };
        match read() {
            Ok(s) => s,
            Err(e) => {
                if Self::path().is_ok_and(|p| p.exists()) {
                    warn!("ignoring unreadable settings: {e:#}");
                }
                Self::default()
            }
        }
    }

    pub fn save(&self) {
        let write = || -> Result<()> {
            let path = Self::path()?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            Ok(std::fs::write(path, toml::to_string_pretty(self)?)?)
        };
        if let Err(e) = write() {
            warn!("settings not saved: {e:#}");
        }
    }
}

fn entry(server: &str) -> Result<keyring::Entry> {
    Ok(keyring::Entry::new(SERVICE, &format!("{}@{server}", Settings::profile()))?)
}

/// `SLEEP_TOKEN` signs in without the keychain (headless machines, testing).
pub fn load_token(server: &str) -> Option<String> {
    if let Ok(token) = std::env::var("SLEEP_TOKEN") {
        return Some(token);
    }
    entry(server).and_then(|e| Ok(e.get_password()?)).ok()
}

pub fn save_token(server: &str, token: &str) {
    if let Err(e) = entry(server).and_then(|e| Ok(e.set_password(token)?)) {
        warn!("the login will not be remembered: {e:#}");
    }
}

pub fn forget_token(server: &str) {
    let _ = entry(server).and_then(|e| Ok(e.delete_credential()?));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Settings {
        let mut s: Settings = toml::from_str(text).unwrap();
        s.complete_nodes();
        s
    }

    /// The kinds of the nodes on the way from one to the other.
    fn row<'a>(s: &'a Settings, from: &str, to: &str) -> Vec<&'a str> {
        let next = |at: &str| s.sound.wires.iter().find(|w| w.from.node == at).map(|w| w.to.node.as_str());
        let nodes = std::iter::successors(next(from), |at| next(at)).take_while(|at| *at != to);
        nodes.map(|id| s.sound.slot(id).unwrap().kind()).collect()
    }

    fn rows(s: &Settings) -> [Vec<&str>; 2] {
        [row(s, graph::MICROPHONE, graph::VOICE), row(s, graph::PEOPLE, graph::SPEAKERS)]
    }

    #[test]
    fn new_users_get_the_usual_nodes() {
        let s = parse("");
        assert_eq!(rows(&s), [["rn_noise"], ["clarity"]]);
        assert!(s.only_speech && !s.plays_sounds());
    }

    #[test]
    fn a_plugin_that_is_not_allowed_does_not_run() {
        let s =
            parse("[sound]\nwires = [\"in:0 > pad:0\", \"pad:0 > out:0\"]\n[[sound.nodes]]\nid = \"pad\"\non = true");
        assert!(s.sound.slot("pad").unwrap().on);
        assert!(!s.running().slot("pad").unwrap().on);
        assert_eq!(row(&s, graph::MICROPHONE, graph::VOICE), ["pad"]);
    }

    #[test]
    fn rows_of_nodes_from_before_become_a_graph() {
        let s = parse(
            "username = \"me\"\n[[extensions]]\nid = \"clarity\"\non = true\nvalues = { strength = 70.0 }\n\
             [[extensions]]\nid = \"gate\"\non = false\n[[extensions]]\nid = \"rn_noise\"\non = false\n\
             [[voices]]\nid = \"clarity\"\non = true\nvalues = { strength = 30.0 }",
        );
        assert_eq!((s.username.as_str(), s.only_speech), ("me", false));
        // Those that were off do not stand in the way any more.
        assert_eq!(rows(&s), [["clarity"], ["clarity"]]);
        let strength = |id: &str| s.sound.slot(id).unwrap().values["strength"];
        assert_eq!((strength("clarity"), strength("clarity-2")), (70.0, 30.0));
        assert!(s.sound.reaches(graph::PEOPLE_SOUNDS, graph::SPEAKERS) && !s.sound.slot("rn_noise").unwrap().on);
        // Whoever had nothing for the others gets the usual.
        let s = parse("[[extensions]]\nid = \"rn_noise\"\non = false");
        assert_eq!(rows(&s), [vec![], vec!["clarity"]]);
        let s = parse("[[voices]]\nid = \"clarity\"\non = false");
        assert_eq!(rows(&s), [vec!["rn_noise"], vec![]]);
    }

    #[test]
    fn two_graphs_become_one() {
        let s = parse(
            "[microphone]\nwires = [\"in:0 > clarity:0\", \"clarity:0 > out:0\", \"pad:0 > out:1\"]\n\
             nodes = [{ id = \"clarity\", on = true }, { id = \"pad\", on = true }]\n\
             [speakers]\nwires = [\"in:0 > rn_noise:0\", \"rn_noise:0 > clarity:0\", \"clarity:0 > out:0\"]\n\
             nodes = [{ id = \"rn_noise\", on = false }, { id = \"clarity\", on = true }]",
        );
        assert_eq!(rows(&s), [["clarity"], ["clarity"]]);
        assert!(s.sound.reaches("pad", graph::SOUNDS) && !s.sound.reaches("pad", graph::VOICE));
        let again = parse(&toml::to_string_pretty(&s).unwrap());
        assert_eq!(again, s);
    }

    #[test]
    fn volumes_belong_to_a_person_on_a_server() {
        let mut s = parse("server = \"a\"");
        let (one, two) = (UserId(1), UserId(2));
        s.set_volume(one, Heard::Voice, 50);
        s.set_volume(one, Heard::Sounds, 0);
        s.set_volume(two, Heard::Screen, 900);
        let mut s = parse(&toml::to_string_pretty(&s).unwrap());
        let volumes =
            |s: &Settings, user| [Heard::Voice, Heard::Sounds, Heard::Screen].map(|heard| s.volume(user, heard));
        assert_eq!((volumes(&s, one), volumes(&s, two)), ([50, 0, 100], [100, 100, 200]));
        assert_eq!(s.gains()[&1], Gains { voice: 0.25, sounds: 0.0 });
        assert_eq!((s.gains()[&2], s.gain(two, Heard::Screen)), (Gains::default(), 4.0));
        // Somebody else has the same number there.
        s.server = "b".into();
        assert_eq!(volumes(&s, one), [100; 3]);
        assert!(s.gains().is_empty());
    }

    #[test]
    fn wires_and_values_survive_saving() {
        let mut s = parse("plugins = [\"gigaedge\"]");
        let another = s.sound.add("clarity");
        let first = s.sound.wires.iter().find(|w| w.from.node == graph::MICROPHONE).unwrap().clone();
        s.sound.put_into(&another, &first);
        s.sound.remove("rn_noise");
        s.sound.nodes[0].values.insert("volume".into(), 70.0);
        s.sound.disconnect(&Wire::between(graph::PEOPLE_SOUNDS, graph::SPEAKERS));
        s.only_speech = false;
        assert_eq!(parse(&toml::to_string_pretty(&s).unwrap()), s);
    }
}
