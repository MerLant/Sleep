//! For viewers that draw by themselves: evens out how pictures arrive.

/// Decides when a picture is shown. If it were shown as it arrives, one that
/// comes close to a refresh of the screen would now make it and now miss it.
#[derive(Default)]
pub struct Clock {
    last: Option<Shown>,
}

struct Shown {
    time: i64,
    due: i64,
    /// Between the clock of the stream and ours, for a picture that was not
    /// held up on its way.
    offset: i64,
}

impl Clock {
    /// Hides what decoding and the network add to the time a picture takes.
    pub const DELAY: i64 = 25_000_000;

    /// All in nanoseconds. `None` for a picture that is late already.
    pub fn due(&mut self, time: i64, now: i64) -> Option<i64> {
        let arrived = now - time;
        let offset = match &self.last {
            // The quickest one counts, but not forever: the way may have become
            // longer, and the clocks differ a little.
            Some(last) if time > last.time => arrived.min(last.offset + (time - last.time) / 100),
            // The first one, or a stream that has started anew.
            _ => arrived,
        };
        let mut due = time + offset + Self::DELAY;
        if let Some(last) = &self.last {
            // In the order of the stream, whatever the offset does.
            due = due.max(last.due + 1);
        }
        self.last = Some(Shown { time, due, offset });
        (due > now).then_some(due)
    }
}
