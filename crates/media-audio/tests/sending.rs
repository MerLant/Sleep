//! What others get of the user: microphone in, packets out.

mod common;

use common::*;
use sleep_media_audio::graph::{Graph, MICROPHONE, PEOPLE, ROOM, SPEAKERS, Wire};
use sleep_media_audio::{Check, ONLY_SPEECH, Settings};
use sleep_plugin::sound::CHUNK;

#[test]
fn a_voice_is_sent_in_packets() {
    let mut studio = Studio::new(always(Graph::plain()));
    studio.devices.record(&tone(440.0, 0.3, 100 * FRAME));
    let voice = studio.packets();
    assert!(voice.iter().map(|(time, _)| *time).eq((0..100).map(|n| n * FRAME as u64)));
    let heard = &decoded(&voice)[20 * FRAME..];
    assert!((pitch(48_000, heard) - 440.0).abs() < 4.0 && (rms(heard) - 0.212).abs() < 0.02);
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
fn muting_silences_the_microphone_only() {
    let mut graph = Graph::plain();
    let (second, pad) = (graph.add(ROOM), graph.add(BEEPER));
    graph.connect(Wire::between(&pad, &second)).unwrap();
    let mut studio = Studio::new(Settings { muted: true, ..always(graph) });
    beep("440-9999");
    let [own, beeps] = levels(&mut studio, [ROOM, &second], &tone(300.0, 0.3, 100 * CHUNK));
    assert!(own == 0.0 && (beeps - 0.354).abs() < 0.05, "{own} and {beeps}");
}

#[test]
fn silence_is_not_sent() {
    let mut studio = Studio::new(always(Graph::plain()));
    studio.devices.record(&[0.1; 10 * CHUNK]);
    studio.devices.record(&[0.0; 100 * CHUNK]);
    // With a tail, so that the end is not guessed.
    assert_eq!(studio.packets().len(), 5 + 15);
}

#[test]
fn a_source_is_heard_where_it_is_wired_to() {
    let mut studio = Studio::new(always(chain(MIC, [beeper(50.0)])));
    let level = |studio: &mut Studio| {
        beep("440-9999");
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
        let mut studio = Studio::new(settings);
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
    assert_eq!(mine, input);
    assert!(peak(&theirs) > 0.1 && theirs != mine);
    assert!(peak(&record(false, false)) == 0.0);
}

/// How loud the packets of every exit are: of a second, without the first half.
fn levels(studio: &mut Studio, exits: [&str; 2], voice: &[f32]) -> [f32; 2] {
    studio.packets();
    studio.devices.record(voice);
    let all = studio.packets_by_exit();
    exits.map(|exit| {
        let own: Vec<_> = all.iter().filter(|(e, _)| **e == *exit).map(|(_, p)| p).collect();
        if own.len() < 50 { 0.0 } else { rms(&decoded(own)[25 * FRAME..]) }
    })
}

#[test]
fn every_exit_sends_what_is_wired_to_it() {
    let mut graph = Graph::plain();
    let (second, pad) = (graph.add(ROOM), graph.add(BEEPER));
    assert_eq!(pad, BEEPER);
    graph.connect(Wire::between(BEEPER, &second)).unwrap();
    let mut studio = Studio::new(always(graph));
    let exits = [ROOM, &second];
    let voice = tone(300.0, 0.3, 100 * CHUNK);
    beep("440-9999");
    let [own, beeps] = levels(&mut studio, exits, &voice);
    assert!((own - 0.212).abs() < 0.03 && (beeps - 0.354).abs() < 0.05, "{own} and {beeps}");
    // Both together, if the user wants that.
    studio.change(|s| s.graph.connect(Wire::between(MICROPHONE, &second)).unwrap());
    let [own, both] = levels(&mut studio, exits, &voice);
    assert!((own - 0.212).abs() < 0.03 && (both - 0.413).abs() < 0.05, "{own} and {both}");
    studio.change(|s| s.graph.remove(&second));
    let [own, gone] = levels(&mut studio, exits, &voice);
    assert!((own - 0.212).abs() < 0.03 && gone == 0.0, "{own} and {gone}");
}

#[test]
fn only_speech_is_up_to_every_exit() {
    let mut settings = always(Graph::plain());
    let second = settings.graph.add(ROOM);
    settings.graph.connect(Wire::between(MICROPHONE, &second)).unwrap();
    let mut studio = Studio::new(settings);
    // A tone is no speech.
    let voice = tone(3000.0, 0.01, 100 * CHUNK);
    let [always, speech] = levels(&mut studio, [ROOM, &second], &voice);
    assert!(always > 0.0 && speech == 0.0, "{always} and {speech}");
    studio.change(|s| _ = s.graph.slot_mut(&second).unwrap().values.insert(ONLY_SPEECH.id.into(), 0.0));
    assert!(levels(&mut studio, [ROOM, &second], &voice)[1] > 0.0);
}

#[test]
fn an_exit_that_joins_within_a_packet_keeps_the_pace() {
    let mut studio = Studio::new(always(Graph::plain()));
    studio.devices.record(&[0.1; CHUNK]);
    studio.change(|s| {
        let second = s.graph.add(ROOM);
        s.graph.slot_mut(&second).unwrap().values.insert(ONLY_SPEECH.id.into(), 0.0);
        s.graph.connect(Wire::between(MICROPHONE, &second)).unwrap();
    });
    studio.devices.record(&[0.1; 3 * CHUNK]);
    let times: Vec<_> =
        studio.packets_by_exit().into_iter().map(|(exit, (time, _))| (exit.to_string(), time)).collect();
    let (first, second) = (|t| (ROOM.to_owned(), t), |t| ("out-2".to_owned(), t));
    assert_eq!(times, [first(0), second(0), first(FRAME as u64), second(FRAME as u64)]);
}

#[test]
fn nobody_is_sent_back() {
    let mut graph = Graph::plain();
    graph.connect(Wire::between(PEOPLE, ROOM)).unwrap();
    let mut studio = Studio::new(always(graph));
    for (time, data) in spoken(300.0, 0.3, 50) {
        studio.player(1).play(time, data);
        studio.devices.record(&[0.0; FRAME]);
        (0..2).for_each(|_| drop(studio.play()));
    }
    // The codec makes a little noise of silence.
    let sent = peak(&decoded(&studio.packets()));
    assert!(sent < 0.001, "{sent}");
}
