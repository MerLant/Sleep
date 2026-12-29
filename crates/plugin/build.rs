//! Rust promises nothing about the layout of types in memory. In practice the
//! client and a plugin agree on it if the same compiler has built both from the
//! same source of this crate, so `SLEEP_PLUGIN_BUILD` is a hash of these.

use std::hash::{DefaultHasher, Hasher};
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=src");
    let mut hash = DefaultHasher::new();
    let compiler = Command::new(std::env::var_os("RUSTC").unwrap()).arg("-vV").output().unwrap();
    assert!(compiler.status.success(), "rustc -vV: {}", compiler.status);
    hash.write(&compiler.stdout);
    hash.write(std::env::var("TARGET").unwrap().as_bytes());

    let mut files: Vec<PathBuf> = std::fs::read_dir("src").unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    for file in files {
        // Git may have changed the line ends.
        let text = std::fs::read_to_string(file).unwrap().replace('\r', "");
        hash.write_usize(text.len());
        hash.write(text.as_bytes());
    }
    println!("cargo::rustc-env=SLEEP_PLUGIN_BUILD={:016x}", hash.finish());
}
