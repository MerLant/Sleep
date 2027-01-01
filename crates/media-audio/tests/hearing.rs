//! What the user hears of others: packets in, sound out.

mod common;

use std::time::{Duration, Instant};

use common::*;
use sleep_media_audio::graph::{Graph, Track};
use sleep_media_audio::{AudioEvent, CLARITY, Check, Gains, Settings, StreamEncoder, StreamPlayer};
use sleep_plugin::sound::{CHUNK, Source};

fn plain() -> Settings {
    Settings { graph: Graph::plain(), ..Settings::default() }
}

/// 20 ms.
fn play_frame(studio: &mut Studio) -> Vec<f32> {
    [studio.play_mono(), studio.play_mono()].concat()
}

/// Whether the others spoke, as it was told.
fn speaking(studio: &Studio) -> Vec<(i64, bool)> {
    let told = |e| match e {
        AudioEvent::Speaking { source: Some(source), speaking } => Some((source, speaking)),
        _ => None,
    };
    studio.events().into_iter().filter_map(told).collect()
}

/// Hands over the packets in these portions, each together with the time it lasts.
fn hear(studio: &mut Studio, portions: &[Vec<Packet>]) -> Vec<f32> {
    let mut heard = vec![];
    for portion in portions {
        portion.iter().for_each(|(time, data)| studio.engine.play(1, *time, data.clone()));
        portion.iter().for_each(|_| heard.extend(play_frame(studio)));
    }
    heard
}

#[test]
fn speech_survives_loss() {
    let mut studio = Studio::new(plain());
    let mut energy = vec![];
    for (i, (time, data)) in spoken(300.0, 0.3, 100).into_iter().enumerate() {
        if i % 10 != 5 {
            studio.engine.play(1, time, data);
        }
        energy.push(rms(&play_frame(&mut studio)));
    }
    assert_eq!(speaking(&studio), [(1, true)]);
    // RMS of a 0.3 sine is 0.21. A pure tone dips while the decoder re-locks
    // its phase after a loss, so check the average, not each packet.
    let mean = energy[2..].iter().sum::<f32>() / (energy.len() - 2) as f32;
    assert!(mean > 0.15, "too quiet: {mean}");
}

#[test]
fn the_order_of_arrival_does_not_matter() {
    let in_order: Vec<Vec<Packet>> = spoken(300.0, 0.3, 40).chunks(2).map(<[_]>::to_vec).collect();
    let mut swapped = in_order.clone();
    swapped.iter_mut().for_each(|pair| pair.reverse());
    let heard = hear(&mut Studio::new(plain()), &in_order);
    assert!(rms(&heard[10 * FRAME..]) > 0.2);
    assert_eq!(hear(&mut Studio::new(plain()), &swapped), heard);
}

#[test]
fn an_uneven_network_is_learnt() {
    // What is said within 200 ms arrives in two portions: after 60 ms, and at the end.
    let packets = spoken(300.0, 0.3, 200);
    let mut studio = Studio::new(plain());
    let (mut heard, mut sent) = (vec![], 0);
    for now in 1..=packets.len() {
        heard.extend(play_frame(&mut studio));
        if [3, 0].contains(&(now % 10)) {
            packets[sent..now].iter().for_each(|(time, data)| studio.engine.play(1, *time, data.clone()));
            sent = now;
        }
    }
    let holes = |part: &[f32]| part.chunks(CHUNK).filter(|c| rms(c) < 0.1).count();
    let (first, later) = heard[5 * FRAME..].split_at(95 * FRAME);
    assert!(holes(first) > 0 && holes(later) == 0, "{} holes, then {}", holes(first), holes(later));
}

#[test]
fn a_pause_is_silent_and_what_follows_is_whole() {
    let mut studio = Studio::new(plain());
    let all = spoken(300.0, 0.3, 300);
    let one_by_one = |part: &[Packet]| part.iter().map(|p| vec![p.clone()]).collect::<Vec<_>>();
    assert!(rms(&hear(&mut studio, &one_by_one(&all[..30]))[20 * FRAME..]) > 0.2);
    assert_eq!(speaking(&studio), [(1, true)]);
    let pause: Vec<f32> = (0..20).flat_map(|_| play_frame(&mut studio)).collect();
    assert_eq!(peak(&pause[10 * FRAME..]), 0.0);
    assert_eq!(speaking(&studio), [(1, false)]);
    // It is a long time since, and not a loss.
    let after = hear(&mut studio, &one_by_one(&all[250..]));
    let begins = after.iter().position(|s| s.abs() > 0.05).unwrap();
    assert!(begins < 3 * FRAME, "{begins} samples late");
    assert!(after[begins + 2 * FRAME..].chunks(CHUNK).all(|c| rms(c) > 0.1));
}

#[test]
fn a_single_packet_is_heard() {
    let mut studio = Studio::new(plain());
    let (time, data) = spoken(300.0, 0.3, 5).pop().unwrap();
    studio.engine.play(1, time, data);
    let heard: Vec<f32> = (0..20).flat_map(|_| play_frame(&mut studio)).collect();
    assert!(peak(&heard) > 0.05 && peak(&heard[10 * FRAME..]) == 0.0);
    assert_eq!(speaking(&studio), [(1, true), (1, false)]);
}

#[test]
fn a_restarted_sender_is_followed() {
    let mut studio = Studio::new(plain());
    hear(&mut studio, &[spoken(300.0, 0.3, 110).split_off(100)]);
    // Its clock begins at zero again.
    let again: Vec<Vec<Packet>> = spoken(1500.0, 0.3, 50).into_iter().map(|p| vec![p]).collect();
    let heard = &hear(&mut studio, &again)[20 * FRAME..];
    assert!((pitch(48_000, heard) - 1500.0).abs() < 20.0 && rms(heard) > 0.2);
}

#[test]
fn speakers_may_run_at_any_rate() {
    for rate in [44_100, 48_000] {
        let mut studio = Studio::at((48_000, rate), plain());
        let mut heard = vec![];
        for (time, data) in spoken(440.0, 0.3, 100) {
            studio.engine.play(1, time, data);
            heard.extend(play_frame(&mut studio));
        }
        let missing = 2 * rate as usize - heard.len();
        assert!(missing < rate as usize / 25, "{rate}: {missing} samples missing");
        let body = &heard[heard.len() / 4..];
        assert!((pitch(rate, body) - 440.0).abs() < 4.0 && (rms(body) - 0.212).abs() < 0.02, "{rate}");
    }
}

#[test]
fn everything_somebody_sends_has_its_own_volume() {
    let voice = spoken(1000.0, 0.1, 50);
    let mut sender = Studio::ready(Settings { graph: chain(MIC, [beeper(40.0)]), ..Settings::default() });
    sender.message(BEEPER, "1000-100");
    sender.devices.record(&[0.0; 100 * CHUNK]);
    let [_, sounds] = sender.packets();
    for (gains, expected) in [((1.0, 0.0), 0.1), ((0.0, 1.0), 0.4), ((2.0, 0.0), 0.2), ((0.0, 0.0), 0.0)] {
        let gains = Gains { voice: gains.0, sounds: gains.1 };
        let mut studio = Studio::new(Settings { gains: [(1, gains)].into(), ..plain() });
        let mut heard = vec![];
        for (voice, sounds) in voice.iter().zip(&sounds) {
            studio.engine.play(1, voice.0, voice.1.clone());
            studio.engine.play_sounds(1, sounds.0, sounds.1.clone());
            heard.extend(play_frame(&mut studio));
        }
        let level = rms(&heard[heard.len() / 2..]) * std::f32::consts::SQRT_2;
        assert!((level - expected).abs() < 0.02, "{gains:?}: {level}");
        assert_eq!(speaking(&studio), [(1, true)]);
    }
}

#[test]
fn who_is_deaf_or_has_removed_somebody_hears_nothing() {
    let mut studio = Studio::new(plain());
    let mut level = |change: fn(&mut Studio)| {
        change(&mut studio);
        let portions: Vec<_> = spoken(300.0, 0.3, 50).into_iter().map(|p| vec![p]).collect();
        rms(&hear(&mut studio, &portions)[30 * FRAME..])
    };
    assert!(level(|_| {}) > 0.2);
    assert_eq!(level(|s| s.change(|s| s.deafened = true)), 0.0);
    assert!(level(|s| s.change(|s| s.deafened = false)) > 0.2);
    studio.engine.remove(1);
    assert_eq!(peak(&play_frame(&mut studio)), 0.0);
    // Who checks themself is heard by themself all the same.
    studio.change(|s| (s.deafened, s.only_speech) = (true, false));
    studio.change(|s| s.check = Some(Check { as_other: false, hear: true }));
    studio.devices.record(&[0.1; 10 * CHUNK]);
    assert!(peak(&play_frame(&mut studio)) > 0.05);
}

#[test]
fn everybody_goes_through_copies_of_the_nodes_they_reach() {
    const MARK: u32 = 2;
    let mut graph = chain(MIC, [slot(CLARITY), listener(MARK)]);
    for all in ["people:0 > listener:0", "people_sounds:0 > listener:0"] {
        graph.connect(wire(all)).unwrap();
    }
    let mut studio = Studio::ready(Settings { graph, ..Settings::default() });
    let levels = [(Source::Voice(71), 0.1), (Source::Voice(72), 0.2), (Source::Sounds(71), 0.4)];
    let packets = levels.map(|(_, level)| spoken(1000.0, level, 50));
    for n in 0..50 {
        for ((source, _), packets) in levels.iter().zip(&packets) {
            let (time, data) = packets[n].clone();
            match source {
                Source::Sounds(id) => studio.engine.play_sounds(*id, time, data),
                Source::Voice(id) => studio.engine.play(*id, time, data),
                Source::Microphone => unreachable!(),
            }
        }
        studio.devices.record(&[0.0; FRAME]);
        play_frame(&mut studio);
        // The nodes of everybody are made on threads of their own.
        std::thread::sleep(Duration::from_millis(2));
    }
    let heard = heard_by(MARK);
    for (source, level) in levels.into_iter().chain([(Source::Microphone, 0.0)]) {
        let own = heard.iter().find(|h| h.source == source).unwrap();
        assert!((own.peak - level).abs() < 0.03, "{own:?} instead of {level}");
    }
}

#[test]
fn nodes_rest_while_nobody_speaks() {
    const MARK: u32 = 3;
    let mut graph = chain(Track::Voices, [listener(MARK)]);
    graph.connect(wire("people_sounds:0 > listener:0")).unwrap();
    let mut studio = Studio::new(Settings { graph, ..Settings::default() });
    let packets = spoken(300.0, 0.3, 20);
    for n in 0..100 {
        if let Some((time, data)) = packets.get(n) {
            studio.engine.play(1, *time, data.clone());
        }
        play_frame(&mut studio);
        // Until the nodes of this voice are there.
        while heard_by(MARK).len() < 2 {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let blocks = |source| heard_by(MARK).iter().find(|h| h.source == source).unwrap().blocks;
    // While the voice is there, and for the tail after it.
    let voice = blocks(Source::Voice(1));
    assert!((60..100).contains(&voice) && blocks(Source::Sounds(1)) == 0, "{voice} blocks");
}

// ---- streams ----

/// Left and right carry different tones: they must neither mix nor swap.
#[test]
fn the_sound_of_a_stream_stays_stereo() {
    let mut studio = Studio::new(plain());
    let player = studio.engine.stream();
    let mut encoder = StreamEncoder::new().unwrap();
    let start = Instant::now();
    let [left, right] = [300.0, 2000.0].map(|hz| tone(hz, 0.3, 100 * 512));
    let samples: Vec<f32> = left.into_iter().zip(right).flat_map(|(l, r)| [l, r]).collect();
    let mut heard = vec![];
    // Not in whole packets, as systems deliver it.
    for (i, part) in samples.chunks(2 * 512).enumerate() {
        let now = start + Duration::from_micros(i as u64 * 512_000 / 48);
        encoder.push(part, now, |time, data| {
            player.play(time, data);
            (0..2).for_each(|_| heard.extend(studio.play()));
        });
    }
    for (side, expected) in [300.0, 2000.0].into_iter().enumerate() {
        let body: Vec<f32> = heard[heard.len() / 4..].iter().map(|frame| frame[side]).collect();
        let (level, hz) = (rms(&body), pitch(48_000, &body));
        assert!((level - 0.212).abs() < 0.02 && (hz - expected).abs() < 20.0, "{level} at {hz} Hz");
    }
}

#[test]
fn streams_sound_together_each_with_its_own_volume() {
    let mut studio = Studio::new(plain());
    let [first, second] = [studio.engine.stream(), studio.engine.stream()];
    // One is on the left, the other one on the right.
    let packets = [0, 1].map(|side| {
        let on = |sample| [0, 1].map(|s| if s == side { sample } else { 0.0 });
        let samples: Vec<_> = tone(400.0, 0.3, 100 * FRAME).into_iter().flat_map(on).collect();
        let mut packets = vec![];
        StreamEncoder::new().unwrap().push(&samples, Instant::now(), |time, data| packets.push((time, data)));
        packets
    });
    // How loud both sides are, without the first moments.
    let mut heard = |players: [Option<&StreamPlayer>; 2], range: std::ops::Range<usize>| {
        let mut played = vec![];
        for n in range {
            for (player, packets) in players.iter().zip(&packets) {
                let (time, data) = packets[n].clone();
                player.inspect(|p| p.play(time, data));
            }
            (0..2).for_each(|_| played.extend(studio.play()));
        }
        let settled = &played[25 * FRAME..];
        [0, 1].map(|side| rms(&settled.iter().map(|frame| frame[side]).collect::<Vec<_>>()))
    };
    second.gain()(0.5);
    let [left, right] = heard([Some(&first), Some(&second)], 0..50);
    assert!((left - 0.212).abs() < 0.03 && (right - 0.106).abs() < 0.03, "{left} and {right}");
    drop(first);
    let [left, right] = heard([None, Some(&second)], 50..100);
    assert!(left < 0.01 && (right - 0.106).abs() < 0.03, "{left} and {right}");
}

#[test]
fn pauses_are_not_sent_but_keep_the_time() {
    let mut encoder = StreamEncoder::new().unwrap();
    let start = Instant::now();
    let mut times = |sample, at| {
        let mut times = vec![];
        encoder.push(&[sample; 2 * 20 * FRAME], start + Duration::from_millis(at), |time, _| {
            times.push(time / FRAME as u64);
        });
        times
    };
    // Nothing has sounded yet.
    assert!(times(0.0, 0).is_empty());
    assert_eq!(times(0.1, 20), (20..40).collect::<Vec<_>>());
    assert_eq!(times(0.0, 40), (40..50).collect::<Vec<_>>());
    // The system was silent for a second.
    assert_eq!(times(0.1, 1040)[0], 60 + 51);
}
