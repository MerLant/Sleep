//! Adaptive playout buffer for one remote speaker.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::FRAME;

const STEP: u64 = FRAME as u64;
const MIN_TARGET: usize = 2;
const MAX_TARGET: usize = 10;
/// Concealed frames before an empty buffer counts as the end of speech.
const MAX_CONCEAL: usize = 3;
/// A larger hole is a pause in speech, not packet loss.
const TALKSPURT_GAP: u64 = 10 * STEP;
/// Calm playback needed before the delay shrinks by a frame: 10 s.
const CALM: usize = 500;

#[derive(Debug, PartialEq)]
pub enum Playout {
    Packet(Arc<[u8]>),
    /// Conceal one frame. The following packet, if already here, carries
    /// forward error correction data for the lost one.
    Lost(Option<Arc<[u8]>>),
    Silence,
}

pub struct JitterBuffer {
    packets: BTreeMap<u64, Arc<[u8]>>,
    /// Media time due next; `None` while filling up.
    next: Option<u64>,
    waited: usize,
    concealed: usize,
    calm: usize,
    target: usize,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self { packets: BTreeMap::new(), next: None, waited: 0, concealed: 0, calm: 0, target: MIN_TARGET }
    }
}

impl JitterBuffer {
    pub fn push(&mut self, time: u64, data: Arc<[u8]>) {
        if self.next.is_some_and(|next| time < next) {
            // Too late to play: the delay is too short for this network.
            // (A far older time is a restarted sender, handled as a new spurt.)
            if self.next.is_some_and(|next| next - time < TALKSPURT_GAP) {
                self.grow();
                return;
            }
            self.packets.clear();
            self.next = None;
        }
        self.packets.insert(time, data);
        // A stalled consumer must not accumulate unbounded delay.
        while self.packets.len() > 2 * MAX_TARGET {
            self.packets.pop_first();
        }
    }

    fn grow(&mut self) {
        self.target = (self.target + 1).min(MAX_TARGET);
        self.calm = 0;
    }

    /// Called every 20 ms of playback.
    pub fn pop(&mut self) -> Playout {
        let Some(next) = self.next else {
            if self.packets.is_empty() {
                return Playout::Silence;
            }
            self.waited += 1;
            // The wait bound releases short utterances that never fill it.
            if self.packets.len() < self.target && self.waited <= self.target {
                return Playout::Silence;
            }
            self.waited = 0;
            self.next = self.packets.first_key_value().map(|(t, _)| *t);
            return self.pop();
        };

        let Some(first) = self.packets.first_key_value().map(|(t, _)| *t) else {
            self.concealed += 1;
            if self.concealed > MAX_CONCEAL {
                self.concealed = 0;
                self.next = None;
                return Playout::Silence;
            }
            // `next` stays put: a late packet then still plays, and playback
            // is simply delayed by the concealed time.
            return Playout::Lost(None);
        };
        if self.concealed > 0 {
            // Packets resumed after an underrun, so it was jitter.
            self.concealed = 0;
            self.grow();
        }

        if first >= next + TALKSPURT_GAP {
            self.next = None;
            return self.pop();
        }
        if first >= next + STEP {
            self.next = Some(next + STEP);
            let successor = (first < next + 2 * STEP).then(|| self.packets[&first].clone());
            return Playout::Lost(successor);
        }

        self.calm += 1;
        if self.calm >= CALM {
            self.calm = 0;
            self.target = (self.target - 1).max(MIN_TARGET);
        }
        // Clock drift or a burst left us behind: skip a frame to catch up.
        if self.packets.len() > self.target + 3 {
            self.packets.pop_first();
        }
        match self.packets.pop_first() {
            Some((time, data)) => {
                self.next = Some(time + STEP);
                Playout::Packet(data)
            }
            None => Playout::Silence,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(n: u8) -> Arc<[u8]> {
        vec![n].into()
    }
    fn push(b: &mut JitterBuffer, n: u8) {
        b.push(u64::from(n) * STEP, p(n));
    }

    #[test]
    fn reorders_and_starts_after_the_target_delay() {
        let mut b = JitterBuffer::default();
        push(&mut b, 1);
        assert_eq!(b.pop(), Playout::Silence);
        push(&mut b, 3);
        push(&mut b, 2);
        assert_eq!(b.pop(), Playout::Packet(p(1)));
        assert_eq!(b.pop(), Playout::Packet(p(2)));
        assert_eq!(b.pop(), Playout::Packet(p(3)));
    }

    #[test]
    fn a_lost_packet_is_concealed_with_its_successor() {
        let mut b = JitterBuffer::default();
        for n in [1, 2, 4] {
            push(&mut b, n);
        }
        b.pop();
        b.pop();
        assert_eq!(b.pop(), Playout::Lost(Some(p(4))));
        assert_eq!(b.pop(), Playout::Packet(p(4)));
    }

    #[test]
    fn short_utterance_is_released() {
        let mut b = JitterBuffer::default();
        push(&mut b, 1);
        let played = (0..4).any(|_| b.pop() == Playout::Packet(p(1)));
        assert!(played);
    }

    #[test]
    fn a_pause_in_speech_is_not_concealed() {
        let mut b = JitterBuffer::default();
        push(&mut b, 1);
        push(&mut b, 2);
        b.pop();
        b.pop();
        push(&mut b, 200);
        push(&mut b, 201);
        assert_eq!(b.pop(), Playout::Packet(p(200)));
    }

    #[test]
    fn late_packets_raise_the_delay() {
        let mut b = JitterBuffer::default();
        for n in [5, 6, 7] {
            push(&mut b, n);
        }
        b.pop();
        b.pop();
        push(&mut b, 5);
        assert_eq!(b.target, MIN_TARGET + 1);
        assert_eq!(b.pop(), Playout::Packet(p(7)));
    }

    #[test]
    fn underrun_ends_in_silence() {
        let mut b = JitterBuffer::default();
        push(&mut b, 1);
        push(&mut b, 2);
        b.pop();
        b.pop();
        for _ in 0..MAX_CONCEAL {
            assert_eq!(b.pop(), Playout::Lost(None));
        }
        assert_eq!(b.pop(), Playout::Silence);
        assert_eq!(b.target, MIN_TARGET, "the end of speech is not jitter");
    }

    #[test]
    fn a_restarted_sender_is_followed() {
        let mut b = JitterBuffer::default();
        push(&mut b, 100);
        push(&mut b, 101);
        b.pop();
        push(&mut b, 1);
        push(&mut b, 2);
        assert_eq!(b.pop(), Playout::Packet(p(1)));
    }
}
