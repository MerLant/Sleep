//! `include/sleep_plugin.h` is written by this test, from the types in `src`:
//!
//! ```bash
//! UPDATE_HEADER=1 cargo test -p sleep-plugin --test header
//! ```

use std::path::Path;

use cbindgen::{Builder, Config, DocumentationStyle, Language, Style};

const ABOUT: &str = "\
/* Sleep plugins. Generated from crates/plugin/src, do not edit.
 *
 * A plugin is a folder with a library named plugin.dylib, plugin.so or
 * plugin.dll in it, next to whatever files it needs. The library exports one or
 * several of the functions at the end of this file: for sound, for capturing the
 * screen, and for encoding and decoding video. It is loaded into the client's
 * process, with all of the client's rights, and never unloaded. What these
 * functions return must stay valid forever. Text is UTF-8.
 *
 * Sound: a node handles one track, the microphone or a received voice, in blocks
 * of 10 ms at 48 kHz, one node after another in the order the user chose. Every
 * track gets a node of its own from create(), and several may exist and run at
 * once, on different threads: keep signal state in the node, never in globals.
 * The functions of one node are never called at the same time. */";

const EXPORTS: &str = "\
#if defined(_WIN32)
#define SLEEP_EXPORT __declspec(dllexport)
#else
#define SLEEP_EXPORT __attribute__((visibility(\"default\")))
#endif

#ifdef __cplusplus
extern \"C\" {
#endif

SLEEP_EXPORT const sleep_library *sleep_plugin_library(void);
SLEEP_EXPORT const sleep_screen *sleep_plugin_screen(void);
SLEEP_EXPORT const sleep_codec *sleep_plugin_codec(void);

#ifdef __cplusplus
}
#endif";

/// Rust names and those in C. What is not here is not in the header.
const NAMES: &[(&str, &str)] = &[
    ("ABI_VERSION", "SLEEP_ABI_VERSION"),
    ("SAMPLE_RATE", "SLEEP_SAMPLE_RATE"),
    ("CHUNK", "SLEEP_CHUNK"),
    ("MAX_CHANNELS", "SLEEP_MAX_CHANNELS"),
    ("SWITCH", "SLEEP_SWITCH"),
    ("RANGE", "SLEEP_RANGE"),
    ("ANYWHERE", "SLEEP_ANYWHERE"),
    ("BEFORE_GATE", "SLEEP_BEFORE_GATE"),
    ("AFTER_GATE", "SLEEP_AFTER_GATE"),
    ("OFF", "SLEEP_OFF"),
    ("MICROPHONE", "SLEEP_MICROPHONE"),
    ("VOICES", "SLEEP_VOICES"),
    ("FILE", "SLEEP_EVENT_FILE"),
    ("STOP", "SLEEP_EVENT_STOP"),
    ("BGRA", "SLEEP_FRAME_BGRA"),
    ("PIXEL_BUFFER", "SLEEP_FRAME_PIXEL_BUFFER"),
    ("Block", "sleep_block"),
    ("RawParam", "sleep_param"),
    ("RawEvent", "sleep_event"),
    ("RawPlugin", "sleep_plugin"),
    ("Library", "sleep_library"),
    ("Frame", "sleep_frame"),
    ("RawRequest", "sleep_screen_request"),
    ("RawEvents", "sleep_screen_events"),
    ("Add", "sleep_screen_add"),
    ("RawScreen", "sleep_screen"),
    ("EncoderConfig", "sleep_encoder_config"),
    ("RawPacket", "sleep_packet"),
    ("OnPacket", "sleep_on_packet"),
    ("RawDecoderEvents", "sleep_decoder_events"),
    ("RawCodec", "sleep_codec"),
];

fn header() -> String {
    let mut config = Config {
        language: Language::C,
        style: Style::Both,
        documentation_style: DocumentationStyle::C99,
        header: Some(ABOUT.into()),
        include_guard: Some("SLEEP_PLUGIN_H".into()),
        no_includes: true,
        sys_includes: vec!["stdint.h".into()],
        trailer: Some(EXPORTS.into()),
        line_length: 120,
        tab_width: 2,
        ..Config::default()
    };
    config.export.include = NAMES.iter().map(|(rust, _)| (*rust).to_owned()).collect();
    config.export.exclude = vec!["ENTRY".into(), "Entry".into()];
    config.export.rename = NAMES.iter().map(|(rust, c)| ((*rust).to_owned(), (*c).to_owned())).collect();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let files = ["lib.rs", "raw.rs", "screen.rs", "codec.rs"];
    let builder = files.iter().fold(Builder::new().with_config(config), |b, file| b.with_src(src.join(file)));
    let mut text = vec![];
    builder.generate().unwrap().write(&mut text);
    // cbindgen names the constants of a type after it.
    String::from_utf8(text).unwrap().replace("#define sleep_block_", "#define SLEEP_")
}

#[test]
fn the_header_is_up_to_date() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("include/sleep_plugin.h");
    let header = header();
    if std::env::var_os("UPDATE_HEADER").is_some() {
        std::fs::write(&path, &header).unwrap();
    }
    assert!(
        std::fs::read_to_string(&path).unwrap() == header,
        "run: UPDATE_HEADER=1 cargo test -p sleep-plugin --test header"
    );
}
