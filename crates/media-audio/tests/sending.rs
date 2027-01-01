//! What others get of the user: microphone in, packets out.

mod common;

use common::*;
use sleep_media_audio::graph::{Graph, PEOPLE, SPEAKERS, Wire};
use sleep_media_audio::{Check, Settings};
use sleep_plugin::sound::CHUNK;

#[test]
fn a_voice_is_sent_from_a_microphone_at_any_rate() {
    for rate in [48_000, 44_100, 16_000] {
        let mut studio = Studio::at((rate, 48_000), always(Graph::plain()));
        // Irregular blocks, as devices deliver them.
        for block in tone_at(rate, 440.0, 0.3, 2 * rate as usize).chunks(333) {
            studio.devices.record(block);
        }
        let voice = studio.packets();
        assert!((97..=100).contains(&voice.len()), "{rate}: {} packets", voice.len());
        assert!(voice.iter().enumerate().all(|(n, (time, _))| *time == (n * FRAME) as u64));
        let heard = &decoded(&voice)[20 * FRAME..];
        assert!((pitch(48_000, heard) - 440.0).abs() < 4.0 && (rms(heard) - 0.212).abs() < 0.02, "{rate}");
    }
}

#[test]
fn muting_stops_packets_but_not_the_clock() {
    let mut studio = Studio::new(Settings { muted: true, ..always(Graph::plain()) });
    studio.devices.record(&[0.1; 20 * CHUNK]);
    assert!(studio.events().is_empty());
    studio.change(|s| s.muted = false);
    studio.devices.record(&[0.1; FRAME]);
    let voice = studio.packets();
    assert_eq!(voice.iter().map(|(time, _)| *time).collect::<Vec<_>>(), [10 * FRAME as u64]);
}

#[test]
fn a_voice_without_a_wire_is_not_sent() {
    let mut studio = Studio::new(always(Graph { wires: vec![], nodes: vec![] }));
    studio.devices.record(&[0.1; 10 * CHUNK]);
    assert!(studio.events().is_empty());
}

#[test]
fn muting_ends_sounds() {
    let mut studio = Studio::ready(always(chain(MIC, [beeper(30.0)])));
    studio.message(BEEPER, "440-100");
    studio.devices.record(&[0.0; 10 * CHUNK]);
    assert_eq!(studio.packets().len(), 5);
    studio.change(|s| s.muted = true);
    studio.devices.record(&[0.0; 10 * CHUNK]);
    // Nor does it go on afterwards, or start while nobody would hear it.
    studio.message(BEEPER, "440-100");
    studio.change(|s| s.muted = false);
    studio.devices.record(&[0.0; 80 * CHUNK]);
    // The first packets still have the last moment of before.
    let heard = decoded(&studio.packets());
    assert!(heard.iter().skip(3 * FRAME).all(|s| s.abs() < 0.01));
}

#[test]
fn a_source_is_heard_where_it_is_wired_to() {
    let mut studio = Studio::ready(always(chain(MIC, [beeper(50.0)])));
    let level = |studio: &mut Studio| {
        studio.message(BEEPER, "440-9999");
        studio.packets();
        studio.devices.record(&[0.0; 100 * CHUNK]);
        let packets = studio.packets();
        if packets.len() < 50 { 0.0 } else { rms(&decoded(&packets)[25 * FRAME..]) }
    };
    assert!((level(&mut studio) - 0.354).abs() < 0.03);
    studio.change(|s| s.graph.wires.retain(|w| !w.touches(BEEPER)));
    assert!(level(&mut studio) < 0.01);
}

#[test]
fn a_check_is_heard_by_the_user_and_nobody_else() {
    let input = tone(150.0, 0.3, 100 * CHUNK);
    let record = |as_other, hear| {
        let mut settings = always(chain(MIC, [beeper(50.0)]));
        settings.muted = true;
        let clarity = settings.graph.add("clarity");
        settings.graph.put_into(&clarity, &Wire::between(PEOPLE, SPEAKERS));
        let mut studio = Studio::ready(settings);
        studio.change(|s| (s.check, s.muted) = (Some(Check { as_other, hear }), false));
        let mut heard = vec![];
        for chunk in input.chunks(CHUNK) {
            studio.devices.record(chunk);
            // Changes do not interrupt it.
            studio.change(|_| {});
            heard.extend(studio.play_mono());
        }
        assert!(studio.events().is_empty());
        // It is over: the others hear the user again.
        studio.change(|s| s.check = None);
        studio.devices.record(&[0.1; 10 * CHUNK]);
        assert_eq!(studio.packets().len(), 5);
        heard
    };
    let [mine, theirs] = [false, true].map(|as_other| record(as_other, true));
    assert_eq!(mine[5 * CHUNK..], input[..95 * CHUNK]);
    assert!(peak(&theirs) > 0.1 && theirs != mine);
    assert!(peak(&record(false, false)) == 0.0);
}
