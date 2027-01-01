//! Nodes and the wires between them. A node has inputs and outputs, and that is all
//! anybody knows of it here: not what it does, nor what goes through the wires.

use std::fmt;

use serde::{Deserialize, Serialize};

/// An input or an output of a node.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Port {
    pub node: String,
    pub number: u32,
}

impl Port {
    pub fn new(node: &str, number: u32) -> Self {
        Self { node: node.into(), number }
    }
}

/// From an output to an input. In settings a text like `a:0 > b:1`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct Wire {
    pub from: Port,
    pub to: Port,
}

impl Wire {
    pub fn new(from: Port, to: Port) -> Self {
        Self { from, to }
    }

    /// Between the first ports.
    pub fn between(from: &str, to: &str) -> Self {
        Self::new(Port::new(from, 0), Port::new(to, 0))
    }

    pub fn touches(&self, node: &str) -> bool {
        self.from.node == node || self.to.node == node
    }
}

impl fmt::Display for Wire {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{} > {}:{}", self.from.node, self.from.number, self.to.node, self.to.number)
    }
}

impl From<Wire> for String {
    fn from(wire: Wire) -> Self {
        wire.to_string()
    }
}

impl TryFrom<String> for Wire {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let port = |text: &str| {
            let (node, number) = text.rsplit_once(':')?;
            Some(Port::new(node, number.parse().ok()?))
        };
        let wire = text.split_once(" > ").and_then(|(from, to)| Some(Self::new(port(from)?, port(to)?)));
        wire.ok_or_else(|| format!("not a wire: {text}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Unique in the graph; wires refer to it.
    pub id: String,
    pub inputs: u32,
    pub outputs: u32,
}

/// Why two ports cannot be connected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NoSuchPort,
    Circle,
}

/// The wires never go in a circle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub wires: Vec<Wire>,
}

/// These nodes, and all that something of theirs gets to.
pub fn after<'a>(wires: &'a [Wire], from: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen: Vec<&str> = from.into_iter().collect();
    let mut next = 0;
    while let Some(node) = seen.get(next).copied() {
        for wire in wires.iter().filter(|w| w.from.node == node) {
            if !seen.contains(&wire.to.node.as_str()) {
                seen.push(&wire.to.node);
            }
        }
        next += 1;
    }
    seen
}

impl Graph {
    fn node(&self, id: &str) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// Any number of wires may begin or end at a port.
    pub fn connect(&mut self, wire: Wire) -> Result<(), Refusal> {
        let Wire { from, to } = &wire;
        let there = self.node(&from.node).is_some_and(|n| from.number < n.outputs)
            && self.node(&to.node).is_some_and(|n| to.number < n.inputs);
        if !there {
            return Err(Refusal::NoSuchPort);
        }
        if after(&self.wires, [to.node.as_str()]).contains(&from.node.as_str()) {
            return Err(Refusal::Circle);
        }
        if !self.wires.contains(&wire) {
            self.wires.push(wire);
        }
        Ok(())
    }

    /// Removes the wires of a node, and closes the gap: what went into an input goes to
    /// where the output with the same number went.
    pub fn take_out(&mut self, node: &str) {
        let (own, mut rest): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.wires).into_iter().partition(|w| w.touches(node));
        for into in own.iter().filter(|w| w.to.node == node) {
            for out in own.iter().filter(|w| w.from.node == node && w.from.number == into.to.number) {
                let joined = Wire::new(into.from.clone(), out.to.clone());
                if !rest.contains(&joined) {
                    rest.push(joined);
                }
            }
        }
        self.wires = rest;
    }

    /// Moves a node into a wire. One without an output branches off there, one without an
    /// input joins in. Nothing gets anywhere it did not get before.
    pub fn put_into(&mut self, node: &str, wire: &Wire) {
        if wire.touches(node) || !self.wires.contains(wire) {
            return;
        }
        let Some((inputs, outputs)) = self.node(node).map(|n| (n.inputs, n.outputs)) else { return };
        self.take_out(node);
        if inputs > 0 && outputs > 0 {
            self.wires.retain(|w| w != wire);
        }
        if inputs > 0 {
            let _ = self.connect(Wire::new(wire.from.clone(), Port::new(node, 0)));
        }
        if outputs > 0 {
            let _ = self.connect(Wire::new(Port::new(node, 0), wire.to.clone()));
        }
    }

    /// Drops wires that cannot be: they may come from a file.
    pub fn check_wires(&mut self) {
        for wire in std::mem::take(&mut self.wires) {
            let _ = self.connect(wire);
        }
    }
}
