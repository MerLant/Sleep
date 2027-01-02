//! What there is in PipeWire, and which of it has to be linked to us.

use std::collections::HashMap;

use sleep_video_common::programs::{App, Listen};

/// A process that is connected to PipeWire.
#[derive(Debug, Default, Clone)]
pub struct Program {
    pub id: Option<u32>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Port {
    pub node: u32,
    pub channel: String,
    pub output: bool,
}

/// Whether it is this client, or another one that runs beside it: that one plays
/// the voices of a channel, too.
fn is_us(pid: u32) -> bool {
    let executable = |pid: &str| Some(std::fs::read_link(format!("/proc/{pid}/exe")).ok()?.file_name()?.to_owned());
    pid == std::process::id() || executable(&pid.to_string()).is_some_and(|name| Some(name) == executable("self"))
}

/// What we know about streams and their ports, by the number of the object.
#[derive(Default)]
pub struct Graph {
    /// Only those that have introduced themselves.
    pub programs: HashMap<u32, Program>,
    /// Streams to the speakers, with the program each belongs to.
    pub players: HashMap<u32, u32>,
    pub ports: HashMap<u32, Port>,
}

impl Graph {
    /// Name of the program that plays this stream. `None` for our own, and while it
    /// is not known whose it is.
    fn name(&self, player: u32) -> Option<&str> {
        let program = self.programs.get(self.players.get(&player)?)?;
        if program.id.is_some_and(is_us) {
            return None;
        }
        let name = program.name.as_deref().unwrap_or("Без названия");
        // Programs that use ALSA are introduced by a part of PipeWire.
        Some(name.strip_prefix("PipeWire ALSA [").and_then(|n| n.strip_suffix(']')).unwrap_or(name))
    }

    /// Programs that can be listened to.
    pub fn apps(&self) -> Vec<App> {
        let names = self.players.keys().filter_map(|p| self.name(*p));
        let mut list: Vec<_> = names.map(|n| App { id: n.into(), name: n.into() }).collect();
        list.sort_by_cached_key(|a| (a.name.to_lowercase(), a.name.clone()));
        list.dedup();
        list
    }

    /// Pairs of ports that `ours` needs to hear all this.
    pub fn wanted(&self, listen: &Listen, ours: u32) -> Vec<(u32, u32)> {
        let is_wanted = |name: &str| match listen {
            Listen::Everything => true,
            Listen::App(wanted) => wanted == name,
        };
        let inputs: Vec<_> = self.ports.iter().filter(|(_, p)| p.node == ours && !p.output).collect();
        let outputs = self.ports.iter().filter(|(_, p)| p.output && self.name(p.node).is_some_and(is_wanted));
        outputs
            .flat_map(|(from, output)| {
                let fits = |input: &str| side(&output.channel).is_none_or(|side| side == input);
                inputs.iter().filter(move |(_, i)| fits(&i.channel)).map(|(to, _)| (*from, **to))
            })
            .collect()
    }
}

/// `FL` or `FR`; `None` for both, such as a mono or a centre channel.
fn side(channel: &str) -> Option<&'static str> {
    match channel {
        "FL" | "SL" | "RL" | "FLC" | "TFL" | "TRL" => Some("FL"),
        "FR" | "SR" | "RR" | "FRC" | "TFR" | "TRR" => Some("FR"),
        _ => None,
    }
}
