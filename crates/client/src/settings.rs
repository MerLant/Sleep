//! What the user has chosen. Where it is kept is up to the program; it is changed only by
//! methods of [`Client`](crate::Client), which keep it and make use of it at once.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sleep_media_audio::graph::{self, Graph};
use sleep_media_audio::{Extension, Gains};
use sleep_protocol::UserId;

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
            volumes: vec![],
        }
    }
}

/// What the backend needs of the settings: how everything sounds on the current server.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sound {
    /// The rest of it is up to the backend.
    pub engine: sleep_media_audio::Settings,
    /// Of those whose volume has been changed.
    pub screens: HashMap<UserId, f32>,
}

impl Settings {
    pub(crate) fn audible(&self) -> Sound {
        let here = || self.volumes.iter().filter(|v| v.server == self.server);
        let gains = |v: &Volumes| Gains { voice: Volumes::gain(v.voice), sounds: Volumes::gain(v.sounds) };
        let engine = sleep_media_audio::Settings {
            input: self.input_device.clone(),
            output: self.output_device.clone(),
            graph: self.running(),
            only_speech: self.only_speech,
            gains: here().map(|v| (v.user.0, gains(v))).collect(),
            ..Default::default()
        };
        Sound { engine, screens: here().map(|v| (v.user, Volumes::gain(v.screen))).collect() }
    }

    /// In percent.
    pub fn volume(&self, user: UserId, heard: Heard) -> u32 {
        let known = self.volumes.iter().find(|v| v.user == user && v.server == self.server);
        known
            .map_or(Volumes::NORMAL, |v| match heard {
                Heard::Voice => v.voice,
                Heard::Sounds => v.sounds,
                Heard::Screen => v.screen,
            })
            .min(Volumes::MAX)
    }

    pub(crate) fn set_volume(&mut self, user: UserId, heard: Heard, percent: u32) {
        let known = self.volumes.iter().position(|v| v.user == user && v.server == self.server);
        let at = known.unwrap_or_else(|| {
            let [voice, sounds, screen] = [Volumes::NORMAL; 3];
            self.volumes.push(Volumes { server: self.server.clone(), user, voice, sounds, screen });
            self.volumes.len() - 1
        });
        let volume = &mut self.volumes[at];
        let percent = percent.min(Volumes::MAX);
        match heard {
            Heard::Voice => volume.voice = percent,
            Heard::Sounds => volume.sounds = percent,
            Heard::Screen => volume.screen = percent,
        }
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
        self.sound.nodes.iter().any(|s| {
            s.on && self.usable(s.kind()).is_some_and(|e| e.inputs.is_empty())
                && [graph::VOICE, graph::SOUNDS].iter().any(|end| self.sound.reaches(&s.id, end))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sleep_media_audio::graph::Wire;

    fn parse(text: &str) -> Settings {
        let mut s: Settings = toml::from_str(text).unwrap();
        s.sound.complete();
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
        let sound = s.audible();
        assert_eq!(sound.engine.gains[&1], Gains { voice: 0.25, sounds: 0.0 });
        assert_eq!((sound.engine.gains[&2], sound.screens[&two]), (Gains::default(), 4.0));
        // Somebody else has the same number there.
        s.server = "b".into();
        assert_eq!(volumes(&s, one), [100; 3]);
        assert!(s.audible().engine.gains.is_empty() && s.audible().screens.is_empty());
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
