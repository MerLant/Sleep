//! What others get of the user: microphone in, packets out.

mod common;

use common::*;
use sleep_media_audio::graph::{Graph, PEOPLE, SPEAKERS, Wire};
use sleep_media_audio::{AudioEvent, Check, Settings};
use sleep_plugin::sound::CHUNK;

fn with_beeper(level: f32) -> Settings {
    Settings { graph: chain(MIC, [beeper(level)]), ..Settings::default() }
}

#[test]
fn a_voice_is_sent_from_a_microphone_at_any_rate() {
    for rate in [48_000, 44_100, 16_000] {
        let mut studio = Studio::at((rate, 48_000), always(Graph::plain()));
        // Irregular blocks, as devices deliver them.
        for block in tone_at(rate, 440.0, 0.3, 2 * rate as usize).chunks(333) {
            studio.devices.record(block);
        }
        let [voice, sounds] = studio.packets();
        assert!((97..=100).contains(&voice.len()) && sounds.is_empty(), "{rate}: {} packets", voice.len());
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
    let [voice, _] = studio.packets();
    assert_eq!(voice.iter().map(|(time, _)| *time).collect::<Vec<_>>(), [10 * FRAME as u64]);
}

#[test]
fn a_voice_without_a_wire_is_not_sent() {
    let mut studio = Studio::new(always(Graph { wires: vec![], nodes: vec![] }));
    studio.devices.record(&[0.1; 10 * CHUNK]);
    assert!(studio.events().is_empty());
}

/// Nobody speaks, and the microphone is noisy: others must hear the sound and only the
/// sound.
#[test]
fn a_sound_is_sent_without_speech_and_without_microphone_noise() {
    let mut studio = Studio::ready(with_beeper(1.0));
    studio.message(BEEPER, "0-100");
    let mut seed = 1u32;
    let noise = std::iter::repeat_with(|| {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (seed >> 16) as f32 / 655_360.0 - 0.05
    });
    studio.devices.record(&noise.take(200 * CHUNK).collect::<Vec<_>>());
    let (mut packets, mut speaking) = (vec![], vec![]);
    for event in studio.events() {
        match event {
            AudioEvent::Sounds { time, data } => packets.push((time, data)),
            AudioEvent::Speaking { source: None, speaking: s } => speaking.push(s),
            other => panic!("{other:?}"),
        }
    }
    // And 300 ms of silence after it.
    assert_eq!((packets.len(), speaking), (50 + 15, vec![true, false]));
    assert!(peak(&decoded(&packets)) < 0.03, "the noise is heard");
}

#[test]
fn a_sound_arrives_at_its_own_pitch_and_level() {
    let mut studio = Studio::ready(with_beeper(30.0));
    studio.message(BEEPER, "440-100");
    studio.devices.record(&[0.0; 100 * CHUNK]);
    let [_, sounds] = studio.packets();
    let heard = &decoded(&sounds)[FRAME * 12..];
    assert!((rms(heard) - 0.212).abs() < 0.02, "level {}", rms(heard));
    assert!((pitch(48_000, heard) - 440.0).abs() < 5.0, "pitch {}", pitch(48_000, heard));
}

#[test]
fn muting_ends_sounds() {
    let mut studio = Studio::ready(with_beeper(30.0));
    studio.message(BEEPER, "440-100");
    studio.devices.record(&[0.0; 10 * CHUNK]);
    assert_eq!(studio.packets()[1].len(), 5);
    studio.change(|s| s.muted = true);
    studio.devices.record(&[0.0; 10 * CHUNK]);
    // Nor does it go on afterwards, or start while nobody would hear it.
    studio.message(BEEPER, "440-100");
    studio.change(|s| s.muted = false);
    studio.devices.record(&[0.0; 80 * CHUNK]);
    // The first packet still has the last moment of before.
    let heard = decoded(&studio.packets()[1]);
    assert!(heard.iter().skip(FRAME).all(|s| s.abs() < 0.01));
}

#[test]
fn a_source_is_heard_where_it_is_wired_to() {
    let mut studio = Studio::ready(always(chain(MIC, [beeper(50.0)])));
    let levels = |studio: &mut Studio| {
        studio.message(BEEPER, "440-9999");
        studio.packets();
        studio.devices.record(&[0.0; 100 * CHUNK]);
        studio.packets().map(|packets| if packets.len() < 50 { 0.0 } else { rms(&decoded(&packets)[25 * FRAME..]) })
    };
    let near = |[voice, sounds]: [f32; 2], expected: [f32; 2]| {
        assert!((voice - expected[0]).abs() < 0.03 && (sounds - expected[1]).abs() < 0.03, "{voice} and {sounds}");
    };
    // Beside the voice, as usual.
    near(levels(&mut studio), [0.0, 0.354]);
    // In the voice as well, until the user pulls out both wires.
    studio.change(|s| s.graph.connect(wire("beeper:0 > out:0")).unwrap());
    near(levels(&mut studio), [0.354, 0.354]);
    studio.change(|s| s.graph.wires.retain(|w| !w.touches(BEEPER)));
    near(levels(&mut studio), [0.0, 0.0]);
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
        assert_eq!(studio.packets()[0].len(), 5);
        heard
    };
    let [mine, theirs] = [false, true].map(|as_other| record(as_other, true));
    assert_eq!(mine[5 * CHUNK..], input[..95 * CHUNK]);
    assert!(peak(&theirs) > 0.1 && theirs != mine);
    assert!(peak(&record(false, false)) == 0.0);
}
