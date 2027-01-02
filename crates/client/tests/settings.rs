use sleep_client::settings::Settings;

#[test]
fn settings_survive_saving() {
    let s: Settings = toml::from_str("plugins = [\"audio-graph\", \"channel\"]").unwrap();
    assert_eq!(s.plugins, ["audio-graph", "channel"]);
    assert_eq!(toml::from_str::<Settings>(&toml::to_string_pretty(&s).unwrap()).unwrap(), s);
}
