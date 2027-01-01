//! Who may use whom. A crate that is not in the table, or uses something that is not in its
//! line, fails the test: either the code belongs elsewhere, or the table is to be changed
//! on purpose, together with the one in the README.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

/// All that a plugin may use of ours.
const PLUGIN: &[&str] = &["sleep-plugin", "sleep-plugin-kit"];

/// Crates of the client and the server with those of ours that they may use. Tests and
/// examples may use more.
const ALLOWED: &[(&str, &[&str])] = &[
    // Knows nobody.
    ("sleep-graph", &[]),
    ("sleep-protocol", &[]),
    ("sleep-ui", &[]),
    ("sleep-auth", &[]),
    ("sleep-media-core", &[]),
    // What the client and plugins have agreed on.
    ("sleep-plugin", &[]),
    // For plugins only: nothing of the client may use it.
    ("sleep-plugin-kit", &["sleep-plugin"]),
    // Runs plugins, and is the only one that opens their libraries.
    ("sleep-plugin-host", &["sleep-plugin"]),
    ("sleep-plugin-package", &["sleep-plugin"]),
    ("sleep-plugin-tool", &["sleep-plugin", "sleep-plugin-package"]),
    // The client. Sound knows what a node is, but not where it comes from.
    ("sleep-media-audio", &["sleep-graph", "sleep-plugin"]),
    ("sleep-node-editor", &["sleep-graph", "sleep-ui"]),
    // Everything but the window: the base of bots as well.
    ("sleep-client", &["sleep-media-audio", "sleep-media-core", "sleep-plugin", "sleep-plugin-host", "sleep-protocol"]),
    (
        "sleep-desktop",
        &[
            "sleep-client",
            "sleep-media-audio",
            "sleep-node-editor",
            "sleep-plugin",
            // Parts of the client, though they are plugins.
            "sleep-plugin-channel",
            "sleep-plugin-devices",
            "sleep-plugin-host",
            "sleep-plugin-package",
            "sleep-protocol",
            "sleep-ui",
        ],
    ),
    // The server knows nothing of plugins.
    ("sleep-storage", &["sleep-protocol"]),
    ("sleep-media-sfu", &["sleep-media-core", "sleep-protocol"]),
    ("sleep-server", &["sleep-auth", "sleep-media-core", "sleep-media-sfu", "sleep-protocol", "sleep-storage"]),
];

/// Those that draw. Everything else has to run without a window.
const DRAWS: &[&str] = &["sleep-ui", "sleep-node-editor", "sleep-desktop"];

struct Crate {
    name: String,
    folder: PathBuf,
    is_plugin: bool,
    /// Also those for other systems, but not those for tests.
    uses: BTreeSet<String>,
}

fn crates() -> Vec<Crate> {
    let mut cargo = Command::new(env!("CARGO"));
    cargo.args(["metadata", "--no-deps", "--format-version", "1"]).current_dir(env!("CARGO_MANIFEST_DIR"));
    let metadata: Value = serde_json::from_slice(&cargo.output().unwrap().stdout).unwrap();
    let plugins = format!("{}/plugins/", metadata["workspace_root"].as_str().unwrap().replace('\\', "/"));
    let packages = metadata["packages"].as_array().unwrap().iter();
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    packages
        .map(|package| Crate {
            name: text(&package["name"]),
            folder: Path::new(&text(&package["manifest_path"])).parent().unwrap().to_owned(),
            is_plugin: text(&package["manifest_path"]).replace('\\', "/").starts_with(&plugins),
            uses: package["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["kind"] != "dev")
                .map(|d| text(&d["name"]))
                .collect(),
        })
        .collect()
}

#[test]
fn every_crate_uses_only_what_it_may() {
    let crates = crates();
    let ours: BTreeSet<_> = crates.iter().map(|c| c.name.as_str()).collect();
    let allowed: BTreeMap<_, _> = ALLOWED.iter().copied().collect();
    let mut wrong = vec![];
    for Crate { name, is_plugin, uses, .. } in &crates {
        if name == "sleep-plugin-kit" {
            for dep in ["nnnoiseless", "rubato", "rtrb", "cpal", "opus"] {
                if uses.contains(dep) {
                    wrong.push(format!("audio processing belongs in plugins: {name} uses {dep}"));
                }
            }
        }
        let may = match name.as_str() {
            "sleep-plugin-level"
            | "sleep-plugin-gigaedge"
            | "sleep-plugin-rnnoise"
            | "sleep-plugin-clarity"
            | "sleep-plugin-devices"
            | "sleep-plugin-meter"
            | "sleep-plugin-channel" => Some(&["sleep-plugin"][..]),
            "sleep-plugin-video-mac" | "sleep-plugin-video-portable" | "sleep-plugin-video-windows" => {
                Some(&["sleep-plugin", "sleep-plugin-kit", "sleep-video-audio"][..])
            }
            _ if *is_plugin => Some(PLUGIN),
            _ => allowed.get(name.as_str()).copied(),
        };
        let Some(may) = may else {
            wrong.push(format!("{name} is not in the table"));
            continue;
        };
        let uses: BTreeSet<_> = uses.iter().map(String::as_str).collect();
        let forbidden = uses.intersection(&ours).filter(|used| !may.contains(used));
        wrong.extend(forbidden.map(|used| format!("{name} must not use {used}")));
        if uses.iter().any(|used| used.starts_with("gpui")) && !DRAWS.contains(&name.as_str()) {
            wrong.push(format!("{name} must not use GPUI"));
        }
        if !is_plugin && uses.contains("libloading") && name != "sleep-plugin-host" {
            wrong.push(format!("{name} must not open libraries: that is for sleep-plugin-host"));
        }
    }
    // Nor may the table allow what is not there any more.
    for (name, may) in ALLOWED {
        match crates.iter().find(|c| c.name == *name) {
            None => wrong.push(format!("there is no {name}")),
            Some(c) => {
                wrong.extend(may.iter().filter(|m| !c.uses.contains(**m)).map(|m| format!("{name} does not use {m}")));
            }
        }
    }
    assert!(wrong.is_empty(), "see the table in {}:\n{}", file!(), wrong.join("\n"));
}

/// Rust files in a folder and those below.
fn sources(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().map(|e| e.unwrap().path());
    entries
        .flat_map(|p| if p.is_dir() { sources(&p) } else { vec![p] })
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .collect()
}

/// Tests are in `tests` of their crate. There they can only do what others can do with it,
/// and the code cannot behave differently because it is being tested.
#[test]
fn tests_are_apart_from_the_code() {
    let is_test = |line: &str| {
        let line = line.trim_start();
        let for_compiler = line.starts_with("#[") || line.starts_with("#![") || line.contains("cfg!(");
        for_compiler && line.split(|c: char| !c.is_alphanumeric() && c != '_').any(|word| word == "test")
    };
    assert!(["#[test]", "    #[cfg(test)]", "#[tokio::test]", "if cfg!(test) {"].into_iter().all(is_test));
    let mut wrong = vec![];
    for file in crates().iter().flat_map(|c| sources(&c.folder.join("src"))) {
        let text = std::fs::read_to_string(&file).unwrap();
        let lines = text.lines().enumerate().filter(|(_, line)| is_test(line));
        wrong.extend(lines.map(|(n, line)| format!("{}:{}: {}", file.display(), n + 1, line.trim())));
    }
    assert!(wrong.is_empty(), "move them to tests/ of the crate:\n{}", wrong.join("\n"));
}
