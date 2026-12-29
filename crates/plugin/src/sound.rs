//! The sound of other programs, to go with a screen that the same plugin shows. It
//! need not belong to what is shown: see [`Sound`].

use std::any::Any;
use std::collections::BTreeMap;

use crate::events::Events;

/// A program whose sound can be captured.
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub id: String,
    pub name: String,
}

/// What to capture. Never the client itself: the others would hear themselves.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Listen {
    /// All that the computer plays, but not the client.
    Everything,
    /// One program, by the `id` of an [`App`].
    App(String),
}

/// What is heard, and how loud: from 1 to 100 percent of what it is on the computer.
/// Every one is captured apart, and mixed by the client.
pub type Sounds = BTreeMap<Listen, u32>;

#[derive(Debug)]
pub enum SoundEvent {
    /// 48 kHz, left and right in turn, nominally -1 to 1.
    Samples(Vec<f32>),
    /// It ended by itself.
    Ended(String),
}

/// Takes the sound of one capture, from any thread. Silent once it is stopped.
#[derive(Clone)]
pub struct Sink(Events<SoundEvent>);

impl Sink {
    /// For the client.
    pub fn new(events: Events<SoundEvent>) -> Self {
        Self(events)
    }

    /// 48 kHz, left and right in turn, as it is captured. While nothing sounds,
    /// send silence or nothing at all.
    pub fn samples(&self, samples: Vec<f32>) {
        if !samples.is_empty() {
            self.0.send(SoundEvent::Samples(samples));
        }
    }

    /// It is over, without having been stopped.
    pub fn ended(&self, reason: &str) {
        self.0.send(SoundEvent::Ended(reason.into()));
    }
}

/// The part of a plugin that captures sound.
#[derive(Clone, Copy)]
pub struct Sound {
    /// Programs that can be captured, without the client itself. Runs on any
    /// thread, may be slow and may ask the user for permission.
    pub apps: fn() -> Result<Vec<App>, String>,
    /// Which of these programs would be heard with another one of them anyway, such as a
    /// game with its launcher. They are not captured apart, or they would be heard twice.
    pub within: fn(&[String]) -> Vec<String>,
    /// Captures until the result is dropped. Runs on any thread; several may exist at once.
    pub start: fn(Listen, Sink) -> Result<Box<dyn Any + Send>, String>,
}
