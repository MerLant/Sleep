//! TURN over TCP, for networks that let no UDP through. Both ends are here:
//! the client's [`Relay`], and [`serve`], which relays to our own SFU only.

mod client;
mod server;

use std::time::{Duration, Instant};

pub use client::{Incoming, Relay};
pub use server::{Ticket, Users, serve};
use turn_server_proto::types::Instant as TurnInstant;

const REALM: &str = "sleep";
/// Bytes waiting for a slow connection: a 4K keyframe has to fit. Beyond that packets are dropped, which
/// tells the sender's bandwidth estimation to slow down.
const BACKLOG: usize = 2 * 1024 * 1024;
/// Largest message we ever expect: a datagram and its headers.
const MESSAGE: usize = 4096;

/// The time as the TURN crates count it.
struct Clock(Instant);

impl Clock {
    fn now(&self) -> TurnInstant {
        TurnInstant::from_nanos(self.0.elapsed().as_nanos() as i64)
    }
}

/// How long to sleep until `at`, within reason.
fn pause(at: TurnInstant, now: TurnInstant) -> Duration {
    at.saturating_duration_since(now).clamp(Duration::from_millis(1), Duration::from_secs(1))
}

/// Cuts a TCP stream into STUN messages and ChannelData.
#[derive(Default)]
struct Frames(Vec<u8>);

impl Frames {
    fn push(&mut self, data: &[u8]) {
        self.0.extend_from_slice(data);
    }

    /// The next complete message; an error if the stream makes no sense.
    fn next(&mut self) -> Result<Option<Vec<u8>>, &'static str> {
        let &[kind, _, a, b, ..] = self.0.as_slice() else { return Ok(None) };
        let body = usize::from(u16::from_be_bytes([a, b]));
        let length = match kind >> 6 {
            0 => 20 + body,
            // On TCP, ChannelData is padded to four bytes.
            1 => 4 + body.next_multiple_of(4),
            _ => return Err("not a TURN stream"),
        };
        if length > MESSAGE {
            return Err("oversized message");
        }
        Ok((self.0.len() >= length).then(|| self.0.drain(..length).collect()))
    }
}

/// Bytes on their way into a connection.
#[derive(Default)]
struct Outbox(Vec<u8>);

impl Outbox {
    /// Drops the message if too much is waiting already.
    fn push(&mut self, message: &[u8]) {
        if self.0.len() < BACKLOG {
            self.0.extend_from_slice(message);
        }
    }

    fn sent(&mut self, bytes: usize) {
        self.0.drain(..bytes);
    }
}
