use sleep_plugin_video_portable::links::{Graph, Port, Program};
use sleep_video_common::programs::Listen;

fn port(node: u32, channel: &str, output: bool) -> Port {
    Port { node, channel: channel.into(), output }
}

#[test]
fn programs_are_linked_side_by_side_and_never_ourselves() {
    let mut graph = Graph::default();
    let program = |id, name: &str| Program { id, name: Some(name.into()) };
    graph.programs.insert(1, program(Some(std::process::id()), "Sleep"));
    graph.programs.insert(2, program(Some(0), "PipeWire ALSA [mpv]"));
    graph.programs.insert(3, program(None, "Firefox"));
    // The program of the last stream has not introduced itself yet.
    graph.players.extend([(10, 1), (20, 2), (30, 3), (40, 4)]);
    for (node, channels) in [(10, ["FL", "FR"]), (20, ["FL", "FR"]), (30, ["MONO", ""]), (40, ["FL", "FR"])] {
        for (n, channel) in (0..).zip(channels).filter(|(_, c)| !c.is_empty()) {
            graph.ports.insert(node + 1 + n, port(node, channel, true));
        }
    }
    graph.ports.extend([(51, port(50, "FL", false)), (52, port(50, "FR", false))]);
    // An input of somebody else.
    graph.ports.insert(61, port(60, "FL", false));

    assert_eq!(graph.apps().iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Firefox", "mpv"]);
    let wanted = |listen| {
        let mut wanted = graph.wanted(&listen, 50);
        wanted.sort_unstable();
        wanted
    };
    assert_eq!(wanted(Listen::App("mpv".into())), [(21, 51), (22, 52)]);
    assert_eq!(wanted(Listen::Everything), [(21, 51), (22, 52), (31, 51), (31, 52)]);
    assert!(wanted(Listen::App("Sleep".into())).is_empty());
}
