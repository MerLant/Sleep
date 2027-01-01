//! An editor for graphs: cards from left to right, with wires between them.
//!
//! It does not know what the nodes do or what goes through the wires, and it changes
//! nothing itself. Whoever uses it says with every picture which [`Card`]s and [`Wire`]s
//! there are, and hears of every wish of the user as a [`Change`], to follow or refuse.

pub mod layout;
mod view;

use gpui::{AnyElement, SharedString};

pub use sleep_graph::{Port, Wire};
pub use view::NodeEditor;

/// A node has inputs and outputs, and that is all the editor knows of it.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// Unique in the graph; wires refer to it.
    pub id: SharedString,
    /// Names of the ports.
    pub inputs: Vec<SharedString>,
    pub outputs: Vec<SharedString>,
}

/// A node and what is written on it.
pub struct Card {
    pub node: Node,
    /// It cannot be moved or removed and stays in this lane: in the first column if it has
    /// no inputs, otherwise in the last one. Where the others are follows from the wires.
    pub pinned: Option<usize>,
    pub title: SharedString,
    /// The node does nothing at the moment.
    pub faded: bool,
    pub selected: bool,
    /// Below the title.
    pub body: Vec<AnyElement>,
}

/// A kind of node that the user may add.
#[derive(Debug, Clone, PartialEq)]
pub struct Kind {
    pub id: SharedString,
    pub name: SharedString,
    pub about: SharedString,
}

/// What the user wants.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Connect(Wire),
    Disconnect(Wire),
    /// A new node, in the middle of a wire if there is one.
    Add {
        kind: SharedString,
        into: Option<Wire>,
    },
    /// Moves a node into the middle of a wire.
    Put {
        node: SharedString,
        into: Wire,
    },
    Remove(SharedString),
    /// A click on a card.
    Select(SharedString),
}
