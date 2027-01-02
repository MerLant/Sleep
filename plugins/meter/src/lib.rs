//! Observe the audio graph only while its page is visible.
pub mod delay;
pub mod figures;
pub mod meter;
pub mod readings;

use std::collections::BTreeMap;
use std::sync::mpsc;

use delay::Delay;
use figures::{fullness, number};
use meter::Meter;
use readings::{Lag, Readings};
use sleep_audio_common::{AudioUi, GraphClient, Role, Wire, Work};
use sleep_plugin::events::Listener;
use sleep_plugin::{
    Client, Plugin,
    i18n::Catalog,
    ui::{self, Color, Part, Shape},
};

pub use sleep_audio_common::Track;

const ALL: [Track; 3] = [Track::Microphone, Track::People, Track::Streams];

sleep_plugin::export!(|client| {
    let graph = GraphClient::connect(&client);
    Ok(Box::new(Panel { client, graph, session: None }))
});

struct Panel {
    client: Client,
    graph: GraphClient,
    session: Option<Session>,
}

struct Session {
    _watch: Listener<Work>,
    wires: Vec<Wire>,
    reports: mpsc::Receiver<Readings>,
    latest: Readings,
}

impl Session {
    fn start(client: Client, graph: &GraphClient, wires: Vec<Wire>) -> Option<Self> {
        let (send, work) = mpsc::sync_channel::<(u64, Work)>(20);
        let (report, reports) = mpsc::sync_channel(1);
        let mut tick = 0;
        let watch = graph.watch(move |block| {
            tick += 1;
            let _ = send.try_send((tick, block));
        })?;
        std::thread::spawn(move || {
            let mut meters = ALL.map(|track| (track, Meter::default()));
            let mut last = 0;
            for (tick, block) in work {
                // Never compare across lost blocks.
                if tick != last + 1 {
                    meters = ALL.map(|track| (track, Meter::default()));
                }
                last = tick;
                for (track, meter) in &mut meters {
                    meter.tick(*track, &block);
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
        Some(Self { _watch: watch, wires, reports, latest: Readings::default() })
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.graph.clear_ui("meter");
    }
}

impl Plugin for Panel {
    fn view(&mut self) -> Vec<Part> {
        let state = self.client.state();
        if !self.graph.graph_open() {
            if self.session.take().is_some() {
                self.graph.clear_ui("meter");
            }
            return vec![];
        }
        let wires = self.graph.wires();
        if self.session.as_ref().is_none_or(|s| s.wires != wires) {
            self.session = Session::start(self.client.clone(), &self.graph, wires.clone());
        }
        let Some(session) = self.session.as_mut() else { return vec![] };
        if let Ok(readings) = session.reports.try_recv() {
            session.latest = readings;
        }
        let catalog = &state.catalog;
        let readings = &session.latest;
        let mut cards = BTreeMap::new();
        let mut after_graph = vec![];
        let hint = |label: String| ui::text(label).text_size(12.0).color(Color::Muted).cut();
        for (id, m) in &readings.nodes {
            let text = catalog.tf(
                "node.meter.timing",
                &[("mean", &number(m.timing.mean)), ("peak", &number(m.timing.peak))],
            );
            let mut timing = hint(text);
            if m.timing.peak > 5.0 {
                timing = timing.color(Color::Danger);
            }
            let mut lines = vec![timing];
            if let Some(delay) = m.delay {
                lines.push(hint(delay_text(catalog, delay)));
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
            cards.insert(id.to_string(), vec![ui::column(lines).gap(2.0)]);
        }
        for (source, node) in &readings.nodes {
            let Role::Input(track, _) = node.role else { continue };
            let name = match track {
                Track::Microphone => catalog.t("node.meter.your_voice"),
                Track::People => catalog.t("node.meter.participants"),
                Track::Streams => catalog.t("node.meter.streams"),
            };
            let ways = readings.nodes.iter().filter(|(_, n)| {
                matches!(
                    (track, n.role),
                    (Track::Microphone, Role::Exit(_)) | (Track::People | Track::Streams, Role::Playback)
                )
            });
            let Some(way) = ways
                .filter_map(|(end, _)| readings.way(&wires, track, source, end))
                .find(|w| w.lag != Lag::Nowhere)
            else {
                continue;
            };
            let late = match way.lag {
                Lag::Known { shortest, longest } if shortest != longest => catalog.tf(
                    "node.meter.latency_range",
                    &[("min", &number(shortest)), ("max", &number(longest))],
                ),
                Lag::Known { longest, .. } => delay_text(catalog, Delay::Ms(longest)),
                Lag::Unknown => catalog.t("node.meter.latency_unknown").into(),
                Lag::Nowhere => continue,
            };
            let summary = catalog.tf(
                "node.meter.summary",
                &[
                    ("name", &name),
                    ("mean", &number(way.total.mean)),
                    ("peak", &number(way.total.peak)),
                    ("latency", &late),
                ],
            );
            after_graph.push(hint(summary));
        }
        self.graph.set_ui("meter", AudioUi { cards, after_graph, ..Default::default() });
        vec![]
    }
}

fn delay_text(catalog: &Catalog, delay: Delay) -> String {
    match delay {
        Delay::Measuring => catalog.t("node.meter.latency_measuring").into(),
        Delay::Ms(ms) if ms < 1.0 => catalog.t("node.meter.latency_none").into(),
        Delay::Ms(ms) => catalog.tf("node.meter.latency_ms", &[("ms", &ms.round())]),
        Delay::Unknown => catalog.t("node.meter.latency_unmeasurable").into(),
    }
}
