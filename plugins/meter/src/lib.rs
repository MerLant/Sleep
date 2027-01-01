//! Observe the graph only while its page is visible.
pub mod delay;
pub mod figures;
pub mod meter;
pub mod readings;

use delay::Delay;
use figures::{fullness, number};
use meter::Meter;
use readings::{Lag, Readings};
use sleep_plugin::{
    Client, Plugin,
    sound::{Source, Voice, Watching, Work},
    state::Wire,
    ui::{self, Color, Part, Region, Shape},
};
use std::sync::{Arc, mpsc};

sleep_plugin::export!(|client| Ok(Box::new(Panel { client, session: None })));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Track {
    Microphone,
    People,
    Streams,
}
impl Track {
    const ALL: [Self; 3] = [Self::Microphone, Self::People, Self::Streams];
    fn of(v: &Voice) -> Self {
        match v.source {
            Source::Microphone => Self::Microphone,
            Source::Person(_) if v.speaks => Self::People,
            Source::Person(_) => Self::Streams,
        }
    }
    fn source(self) -> &'static str {
        match self {
            Self::Microphone => "in",
            Self::People => "people",
            Self::Streams => "streams",
        }
    }
}

struct Panel {
    client: Client,
    session: Option<Session>,
}
struct Session {
    _watch: Watching,
    wires: Vec<Wire>,
    reports: mpsc::Receiver<Readings>,
    latest: Readings,
}

impl Session {
    fn start(client: Client, wires: Vec<Wire>) -> Self {
        let (send, work) = mpsc::sync_channel::<(u64, Arc<Work>)>(20);
        let (report, reports) = mpsc::sync_channel(1);
        let mut tick = 0;
        let watch = client.sound().watch(move |block| {
            tick += 1;
            let _ = send.try_send((tick, block));
        });
        std::thread::spawn(move || {
            let mut meters = Track::ALL.map(|track| (track, Meter::default()));
            let mut last = 0;
            for (tick, block) in work {
                // Never compare across lost blocks.
                if tick != last + 1 {
                    meters = Track::ALL.map(|track| (track, Meter::default()));
                }
                last = tick;
                for (track, meter) in &mut meters {
                    meter.tick(*track, &block.voices);
                }
                if tick % 10 != 0 {
                    continue;
                }
                let mut readings = Readings::default();
                for (track, meter) in &mut meters {
                    meter.report(*track, &mut readings);
                }
                if report.try_send(readings).is_ok() {
                    client.ui().redraw();
                }
            }
        });
        Self { _watch: watch, wires, reports, latest: Readings::default() }
    }
}

impl Plugin for Panel {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        if !state.graph {
            self.session = None;
            return vec![];
        }
        if self.session.as_ref().is_none_or(|s| s.wires != state.wires) {
            self.session = Some(Session::start(self.client.clone(), state.wires.clone()));
        }
        let session = self.session.as_mut().unwrap();
        if let Ok(readings) = session.reports.try_recv() {
            session.latest = readings;
        }
        let readings = &session.latest;
        let mut parts = vec![];
        let hint = |label: String| ui::text(label).text_size(12.0).color(Color::Muted).cut();
        for (id, m) in &readings.nodes {
            let mut timing = hint(format!("{} мс, пик {}", number(m.timing.mean), number(m.timing.peak)));
            if m.timing.peak > 5.0 {
                timing = timing.color(Color::Danger);
            }
            let mut lines = vec![timing];
            if let Some(delay) = m.delay {
                lines.push(hint(delay_text(delay)));
            }
            let bars = [(0.0, m.input), (62.0, m.output)].map(|(x, p)| Shape::Rect {
                x,
                y: 0.0,
                width: 58.0 * fullness(p),
                height: 3.0,
                radius: 1.5,
                color: if p > 0.99 { Color::Danger } else { Color::Voice },
            });
            lines.push(ui::canvas((120.0, 3.0), bars));
            parts.push(Part::after(Region::Card(id.to_string()), ui::column(lines).gap(2.0)));
        }
        for (track, name, end) in [
            (Track::Microphone, "Ваш голос", "out"),
            (Track::People, "Голоса собеседников", "speakers"),
            (Track::Streams, "Стримы", "speakers"),
        ] {
            let Some(way) = readings.way(&state.wires, track, end) else { continue };
            let late = match way.lag {
                Lag::Known { shortest, longest } if shortest != longest => {
                    format!("задержка {}–{} мс", number(shortest), number(longest))
                }
                Lag::Known { longest, .. } => delay_text(Delay::Ms(longest)),
                Lag::Unknown => "задержка неизвестна".into(),
                Lag::Nowhere => continue,
            };
            parts.push(Part::after(
                Region::Graph,
                hint(format!("{name}: {} мс, пик {} мс, {late}", number(way.total.mean), number(way.total.peak))),
            ));
        }
        parts
    }
}
fn delay_text(delay: Delay) -> String {
    match delay {
        Delay::Measuring => "идёт замер…".into(),
        Delay::Ms(ms) if ms < 1.0 => "без задержки".into(),
        Delay::Ms(ms) => format!("задержка {} мс", ms.round()),
        Delay::Unknown => "задержку не измерить".into(),
    }
}
