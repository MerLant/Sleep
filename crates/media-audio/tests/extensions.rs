mod common;

use common::{BEEPER, install};
use sleep_media_audio::{Control, Extension, MONO, Param, Values, add_nodes};
use sleep_plugin::sound::Kind;

#[test]
fn bad_values_are_repaired() {
    install();
    let beeper = Extension::find(BEEPER).unwrap();
    let read = |v: f32| beeper.values(&Values::from([("level".into(), v)]));
    assert_eq!(read(70.0), [70.0]);
    assert_eq!(read(900.0), [100.0]);
    assert_eq!(read(f32::NAN), [50.0]);
    assert_eq!(read(-1.0), [0.0]);
    assert_eq!(beeper.values(&Values::new()), [50.0]);
}

#[test]
fn an_id_is_taken_once() {
    install();
    const KIND: Kind = Kind {
        id: "taken",
        name: "",
        about: "",
        inputs: MONO,
        outputs: MONO,
        params: &[],
        recorded: false,
        create: |_, _| Err("не нужно".into()),
    };
    let add = |plugin, kinds| add_nodes(plugin, kinds, |_, _| Err("не нужно".into()));
    assert_eq!(add("first", &[KIND]), Ok(()));
    // Again, with something new.
    assert_eq!(add("first", &[KIND, Kind { id: "later", ..KIND }]), Ok(()));
    assert!(Extension::find("later").is_some());
    assert!(add("second", &[Kind { id: "free", ..KIND }, KIND]).unwrap_err().contains("занят"));
    assert!(Extension::find("free").is_none());
    assert!(add("wrong", &[Kind { id: "../up", ..KIND }]).unwrap_err().contains("неверный id"));
    const STEP: Control = Control::Range { min: 0.0, max: 1.0, step: 0.0, unit: "" };
    const PARAM: Param = Param { id: "step", name: "", initial: 0.0, control: STEP };
    const NAMES: fn() -> Vec<String> = || vec![];
    const CHOICE: Param = Param { control: Control::Choice { none: "", names: NAMES }, ..PARAM };
    assert_eq!(add("first", &[Kind { id: "chooses", params: &[CHOICE], ..KIND }]), Ok(()));
    const WRONG: &[&[Kind]] = &[
        &[Kind { id: "out", ..KIND }],
        &[Kind { id: "never", inputs: &[], outputs: &[], ..KIND }],
        &[Kind { id: "never", params: &[PARAM], ..KIND }],
    ];
    assert!(WRONG.iter().all(|kinds| add("wrong", kinds).is_err()) && Extension::find("never").is_none());
}
