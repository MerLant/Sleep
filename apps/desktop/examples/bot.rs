//! A test participant: joins the first voice channel, hums, plays a higher tone
//! like a soundpad, and shares a moving test picture with sound. Lets one person try voice and screen sharing.
//!
//! `cargo run -p sleep-desktop --example bot -- <host:port> <token> [seconds]`

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use openh264_plugin::{Encoder, Frame};
use sleep_media_audio::StreamEncoder;
use sleep_media_core::{Codec as Rtc, EncodedFrame, Mid, Peer, PeerCommand, PeerEvent};
use sleep_plugin::events::Listener;
use sleep_plugin::ui::{self, Picture};
use sleep_plugin_kit::encoding::{Encoder as _, EncoderConfig};
use sleep_plugin_kit::watching::{Pictures, Viewer as _};
use sleep_protocol::*;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

/// Pictures of its own, not a screen, and no window to watch in.
#[path = "../../../plugins/video-portable/src/codec.rs"]
#[allow(dead_code)]
mod openh264_plugin;
#[path = "../../../plugins/watch-portable/src/decoder.rs"]
mod openh264_viewer;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let [_, server, token, rest @ ..] = args.as_slice() else { bail!("usage: bot <host:port> <token> [seconds]") };
    let seconds = rest.first().map_or(Ok(3600), |s| s.parse())?;

    let mut request = format!("ws://{server}/api/v1/ws").into_client_request()?;
    request.headers_mut().insert("authorization", format!("Bearer {token}").parse()?);
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
    let send = async |socket: &mut _, command: ClientCommand| -> Result<()> {
        let socket: &mut tokio_tungstenite::WebSocketStream<_> = socket;
        socket.send(Message::text(serde_json::to_string(&command)?)).await?;
        Ok(())
    };

    let address = tokio::net::lookup_host(server).await?.next().context("unknown host")?;
    let (peer, offer, [own_voice, own_clips]) = Peer::connect(address)?;
    let spec = |name: &str, codec, on_request| TrackSpec { name: name.into(), codec, on_request, note: "bot".into() };
    let always = [track::VOICE, track::SOUNDS].map(|name| spec(name, Codec::Opus, false));
    let in_offer: BTreeMap<_, _> =
        [own_voice, own_clips].map(|m| m.to_string()).into_iter().zip(always.clone()).collect();
    let streams = [(PICTURE, Codec::H264), (SOUND, Codec::Opus)].map(|(name, codec)| spec(name, codec, true));
    let (tx, commands) = unbounded_channel();
    let (event_tx, mut events) = unbounded_channel();
    tokio::spawn(peer.run(commands, event_tx));

    // Picture and hum run on their own threads: drawing must not delay voice.
    let keyframe = Arc::new(AtomicBool::new(true));
    // Known once the server has made room for them.
    let (own_video, own_sound) = (Lane::default(), Lane::default());
    let (video, wanted, lane) = (tx.clone(), keyframe.clone(), own_video.clone());
    std::thread::spawn(move || share(&video, &lane, &wanted).inspect_err(|e| println!("video: {e}")));
    let voice = tx.clone();
    std::thread::spawn(move || hum(&voice, 0, 220.0, own_voice).inspect_err(|e| println!("voice: {e}")));
    let clips = tx.clone();
    std::thread::spawn(move || hum(&clips, 1, 660.0, own_clips).inspect_err(|e| println!("clips: {e}")));
    let (sound, lane) = (tx.clone(), own_sound.clone());
    std::thread::spawn(move || play(&sound, &lane).inspect_err(|e| println!("sound: {e}")));

    // Watches whoever shares and reports what arrives.
    let (mut pictures, mut size) = (0u64, (0, 0));
    let listener = Listener::new(move |p: Picture| {
        pictures += 1;
        if pictures % 60 == 1 || size != (p.width, p.height) {
            size = (p.width, p.height);
            println!("screen: picture {pictures}, {}x{}", p.width, p.height);
        }
    });
    let pictures = Pictures::new(ui::Pictures::new(listener.events()), |_, _| {});
    let mut viewer = openh264_viewer::Viewer::new(pictures).map_err(|e| anyhow!(e))?;

    let (mut me, mut session) = (UserId(0), 0);
    let (mut heard, mut clips, mut tracks) = (0u64, 0u64, HashMap::new());
    let mut opus = opus::Decoder::new(48_000, opus::Channels::Stereo)?;
    let mut sound = vec![];
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(seconds) {
        tokio::select! {
            message = socket.next() => {
                let Some(Ok(message)) = message else { bail!("server closed the connection") };
                let Message::Text(text) = message else { continue };
                match serde_json::from_str(&text)? {
                    ServerEvent::Ready { channels, me: id, .. } => {
                        me = id;
                        let voice = channels.iter().find(|c| c.kind == ChannelKind::Voice).context("no voice channel")?;
                        send(&mut socket, ClientCommand::VoiceJoin { channel_id: voice.id, offer: offer.clone(), tracks: in_offer.clone() }).await?;
                    }
                    ServerEvent::VoiceJoined { session: s, answer, turn, .. } => {
                        session = s;
                        tx.send(PeerCommand::Answer(answer))?;
                        if let Some(Turn { addresses, username, password }) = turn {
                            tx.send(PeerCommand::Turn { addresses, username, password })?;
                        }
                        let tracks = always.iter().chain(&streams).cloned().collect();
                        send(&mut socket, ClientCommand::VoicePublish { tracks }).await?;
                        println!("joined");
                    }
                    ServerEvent::VoiceUpdated { state } if state.user_id != me => {
                        let VoiceState { user_id, tracks, .. } = state;
                        let wanted = tracks.into_iter().filter(|t| t.on_request);
                        let tracks = wanted.map(|t| Track { user_id, name: t.name }).collect();
                        send(&mut socket, ClientCommand::VoiceSubscribe { tracks }).await?;
                    }
                    ServerEvent::VoiceOffer { offer, tracks: now, .. } => {
                        tx.send(PeerCommand::Offer(offer))?;
                        tracks = now.into_iter().map(|t| (Mid::from(t.mid.as_str()), t.track)).collect::<HashMap<_, _>>();
                        for (mid, track) in tracks.iter().filter(|(_, t)| t.user_id == me) {
                            let _ = match track.name.as_str() {
                                PICTURE => own_video.set(*mid),
                                SOUND => own_sound.set(*mid),
                                _ => Ok(()),
                            };
                        }
                    }
                    _ => {}
                }
            }
            event = events.recv() => match event.context("peer is gone")? {
                PeerEvent::Answer(answer) => send(&mut socket, ClientCommand::VoiceAnswer { session, answer }).await?,
                PeerEvent::KeyframeRequested(_) => { println!("keyframe requested"); keyframe.store(true, Ordering::Relaxed); }
                PeerEvent::Media { mid, video: false, frame, .. } if tracks.get(&mid).is_some_and(|t| ![track::VOICE, track::SOUNDS].contains(&t.name.as_str())) => {
                    let mut pcm = [0.0f32; 2 * 5760];
                    let frames = opus.decode_float(&frame.data, &mut pcm, false)?;
                    sound.extend_from_slice(&pcm[..2 * frames]);
                    if sound.len() >= 2 * 48_000 {
                        println!("screen sound: left {}, right {}", describe(&sound, 0), describe(&sound, 1));
                        sound.clear();
                    }
                }
                PeerEvent::Media { mid, .. } if tracks.get(&mid).is_some_and(|t| t.name == track::SOUNDS) => {
                    clips += 1;
                    if clips % 50 == 1 { println!("soundpad packets received: {clips}"); }
                }
                PeerEvent::Media { video: false, .. } => {
                    heard += 1;
                    if heard % 50 == 1 { println!("voice packets received: {heard}"); }
                }
                PeerEvent::Media { video: true, frame, .. } => {
                    if let Err(e) = viewer.decode(&frame.data, frame.time) { println!("decode: {e}"); }
                }
                PeerEvent::Closed(reason) => bail!("media closed: {reason}"),
                _ => {}
            },
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
    Ok(())
}

/// The client numbers its streams, and that is the name of their tracks.
const PICTURE: &str = "1";
const SOUND: &str = "2";

/// One of our own tracks.
type Lane = Arc<OnceLock<Mid>>;

fn share(peer: &UnboundedSender<PeerCommand>, lane: &Lane, keyframe: &AtomicBool) -> Result<()> {
    let (width, height, fps) = (1280u32, 720u32, 30u32);
    let config = EncoderConfig { width, height, fps, bitrate: 3_000_000 };
    let (to_peer, lane) = (peer.clone(), lane.clone());
    let on_packet = move |time, _, data: &[u8]| {
        if let Some(mid) = lane.get() {
            let _ = to_peer.send(PeerCommand::Send(*mid, Rtc::H264, EncodedFrame { time, data: data.into() }));
        }
    };
    let mut encoder = Encoder::new(config, Box::new(on_packet)).map_err(|e| anyhow!(e))?;
    let start = Instant::now();
    for n in 0.. {
        let time = n * u64::from(90_000 / fps);
        let picture = test_picture(width, height, n);
        encoder.encode(&picture, time, keyframe.swap(false, Ordering::Relaxed)).map_err(|e| anyhow!(e))?;
        sleep_until(start + Duration::from_secs(n + 1) / fps);
    }
    Ok(())
}

/// A quiet tone, on for two seconds and off for two. `turn` says whether it is on in
/// the first two or in the others.
fn hum(peer: &UnboundedSender<PeerCommand>, turn: u64, hz: f64, mid: Mid) -> Result<()> {
    let mut opus = opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Audio)?;
    let start = Instant::now();
    for n in 0u64.. {
        if n / 100 % 2 == turn {
            let tone = |i| ((n * 960 + i) as f64 * hz * std::f64::consts::TAU / 48_000.0).sin() as f32 * 0.02;
            let pcm: Vec<f32> = (0..960).map(tone).collect();
            let data = opus.encode_vec_float(&pcm, 1275)?.into();
            if peer.send(PeerCommand::Send(mid, Rtc::Opus, EncodedFrame { time: n * 960, data })).is_err() {
                return Ok(());
            }
        }
        sleep_until(start + Duration::from_millis(20 * (n + 1)));
    }
    Ok(())
}

/// The sound of the test picture: a quiet tone that wanders from left to right.
fn play(peer: &UnboundedSender<PeerCommand>, lane: &Lane) -> Result<()> {
    let mut encoder = StreamEncoder::new()?;
    let start = Instant::now();
    for n in 0u64.. {
        let samples: Vec<f32> = (n * 960..(n + 1) * 960)
            .flat_map(|i| {
                let turn = |hz: f64| (i as f64 * hz * std::f64::consts::TAU / 48_000.0).sin() as f32;
                let (tone, right) = (turn(440.0) * 0.02, f32::midpoint(1.0, turn(0.25)));
                [tone * (1.0 - right), tone * right]
            })
            .collect();
        let mut sent = Ok(());
        encoder.push(&samples, Instant::now(), |time, data| {
            if let Some(mid) = lane.get() {
                sent = peer.send(PeerCommand::Send(*mid, Rtc::Opus, EncodedFrame { time, data }));
            }
        });
        if sent.is_err() {
            return Ok(());
        }
        sleep_until(start + Duration::from_millis(20 * (n + 1)));
    }
    Ok(())
}

/// Level and pitch of one side of a second of sound.
fn describe(sound: &[f32], side: usize) -> String {
    let samples: Vec<f32> = sound.iter().skip(side).step_by(2).copied().collect();
    let power = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
    let waves = samples.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
    format!("{:.0} dB {} Hz", 10.0 * power.max(1e-12).log10(), waves * 48_000 / samples.len())
}

fn sleep_until(at: Instant) {
    std::thread::sleep(at.saturating_duration_since(Instant::now()));
}

/// Red, green, blue and grey bars with a white block moving across.
fn test_picture(width: u32, height: u32, n: u64) -> Frame {
    const BARS: [[u8; 4]; 4] = [[40, 40, 210, 255], [60, 180, 60, 255], [210, 80, 50, 255], [90, 90, 90, 255]];
    let block = (n as u32 * 8) % width;
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let white = (block..block + 80).contains(&x) && (height / 2 - 40..height / 2 + 40).contains(&y);
            data.extend(if white { [255; 4] } else { BARS[(x * 4 / width) as usize] });
        }
    }
    Frame { width, height, stride: width * 4, data: Arc::new(data) }
}
