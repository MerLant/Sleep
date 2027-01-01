use sleep_client::settings::Settings;
use sleep_client::{Client, Fixed};
use sleep_media_audio::graph::{self, Wire};
use sleep_protocol::UserId;

fn parse(text: &str) -> Settings {
    let mut s: Settings = toml::from_str(text).unwrap();
    s.sound.complete();
    s
}

/// The kinds of the nodes on the way from one to the other.
fn row<'a>(s: &'a Settings, from: &str, to: &str) -> Vec<&'a str> {
    let next = |at: &str| s.sound.wires.iter().find(|w| w.from.node == at).map(|w| w.to.node.as_str());
    let nodes = std::iter::successors(next(from), |at| next(at)).take_while(|at| *at != to);
    nodes.map(|id| s.sound.slot(id).unwrap().kind()).collect()
}

fn rows(s: &Settings) -> [Vec<&str>; 2] {
    [row(s, graph::MICROPHONE, graph::ROOM), row(s, graph::PEOPLE, graph::SPEAKERS)]
}

#[test]
fn new_users_get_direct_wires() {
    let s = parse("");
    assert!(rows(&s).iter().all(Vec::is_empty));
    assert!(s.sound.wires.contains(&Wire::between(graph::MICROPHONE, graph::ROOM)));
}

#[test]
fn a_plugin_that_is_not_allowed_does_not_run() {
    let s = parse("[sound]\nwires = [\"in:0 > pad:0\", \"pad:0 > out:0\"]\n[[sound.nodes]]\nid = \"pad\"\non = true");
    assert!(s.sound.slot("pad").unwrap().on);
    assert!(!s.running().slot("pad").unwrap().on);
    assert_eq!(row(&s, graph::MICROPHONE, graph::ROOM), ["pad"]);
}

#[test]
fn volumes_belong_to_a_person_on_a_server() {
    let storage = Fixed { token: String::new(), files: "".into() };
    let settings = Settings { server: "a".into(), ..Settings::default() };
    let (mut client, _updates) = Client::start(settings, storage).unwrap();
    let (one, two) = (UserId(1), UserId(2));
    client.set_volume(one, "", 50);
    client.set_volume(one, "pad", 0);
    client.set_volume(one, "pad", 100);
    client.set_volume(two, "pad", 900);
    let mut s = parse(&toml::to_string_pretty(client.settings()).unwrap());
    let volumes = |s: &Settings, user| ["", "pad"].map(|note| s.volume(user, note));
    assert_eq!((volumes(&s, one), volumes(&s, two)), ([50, 100], [100, 200]));
    assert_eq!(
        s.audible().gains,
        [((1, ""), 0.25), ((1, "pad"), 1.0), ((2, "pad"), 4.0)]
            .map(|((id, note), gain)| ((id, note.to_owned()), gain))
            .into()
    );
    // Somebody else has the same number there.
    s.server = "b".into();
    assert_eq!(volumes(&s, one), [100; 2]);
    assert!(s.audible().gains.is_empty());
}

#[test]
fn wires_and_values_survive_saving() {
    let mut s = parse("plugins = [\"gigaedge\"]");
    let another = s.sound.add("clarity");
    let first = s.sound.wires.iter().find(|w| w.from.node == graph::MICROPHONE).unwrap().clone();
    s.sound.put_into(&another, &first);

    s.sound.nodes[0].values.insert("volume".into(), 70.0);
    s.sound.disconnect(&Wire::between(graph::PEOPLE, graph::SPEAKERS));
    s.sound.add(graph::ROOM);
    assert_eq!(parse(&toml::to_string_pretty(&s).unwrap()), s);
}

#[test]
fn volumes_of_older_versions_are_those_of_voices() {
    let s = parse("server = \"a\"\n[[volumes]]\nserver = \"a\"\nuser = 1\nvoice = 50\nsounds = 20");
    assert_eq!((s.volume(UserId(1), ""), s.volume(UserId(1), "pad")), (50, 100));
}
