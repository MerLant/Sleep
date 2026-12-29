//! A test participant: joins the first voice channel, hums, and shares a
//! moving test picture. Lets one person try voice and screen sharing.
//!
//! `cargo run -p sleep-desktop --example bot -- <host:port> <token> <codec plugin folder> [seconds]`

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use sleep_media_core::{EncodedFrame, Peer, PeerCommand, PeerEvent};
use sleep_media_video::{Codec, Decoder, Encoder, EncoderConfig, Frame, Output};
use sleep_protocol::*;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let [_, server, token, plugin, rest @ ..] = args.as_slice() else {
        bail!("usage: bot <host:port> <token> <codec plugin folder> [seconds]")
    };
    let plugin = Path::new(plugin);
    sleep_media_video::load_plugin(plugin).map_err(|e| anyhow!(e))?;
    let folders = [plugin.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned()];
    let encoding = Codec::for_encoding(&folders).context("the plugin does not encode video")?;
    let decoding = Codec::for_decoding(&folders).context("the plugin does not decode video")?;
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
    let (peer, offer) = Peer::connect(address)?;
    let (tx, commands) = unbounded_channel();
    let (event_tx, mut events) = unbounded_channel();
    tokio::spawn(peer.run(commands, event_tx));

    // Picture and hum run on their own threads: drawing must not delay voice.
    let keyframe = Arc::new(AtomicBool::new(true));
    let (video, wanted) = (tx.clone(), keyframe.clone());
    std::thread::spawn(move || share(&video, encoding, &wanted).inspect_err(|e| println!("video: {e}")));
    let voice = tx.clone();
    std::thread::spawn(move || hum(&voice).inspect_err(|e| println!("voice: {e}")));

    // Watches whoever shares and reports what arrives.
    let mut pictures = 0u64;
    let mut decoder = Decoder::new(decoding, None, move |output| {
        let Output::Picture(p) = output else { return };
        pictures += 1;
        if pictures % 60 == 1 {
            println!("screen: picture {pictures}, {}x{}", p.width(), p.height());
        }
    })?;

    let (mut me, mut session) = (UserId(0), 0);
    let mut heard = 0u64;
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
                        send(&mut socket, ClientCommand::VoiceJoin { channel_id: voice.id, offer: offer.clone() }).await?;
                    }
                    ServerEvent::VoiceJoined { session: s, answer, turn, .. } => {
                        session = s;
                        tx.send(PeerCommand::Answer(answer))?;
                        if let Some(Turn { addresses, username, password }) = turn {
                            tx.send(PeerCommand::Turn { addresses, username, password })?;
                        }
                        send(&mut socket, ClientCommand::VoiceUpdate { muted: false, deafened: false, sharing: true }).await?;
                        println!("joined");
                    }
                    ServerEvent::VoiceUpdated { state } if state.sharing && state.user_id != me => {
                        send(&mut socket, ClientCommand::VoiceWatch { user_id: Some(state.user_id) }).await?;
                    }
                    ServerEvent::VoiceOffer { offer, .. } => tx.send(PeerCommand::Offer(offer))?,
                    _ => {}
                }
            }
            event = events.recv() => match event.context("peer is gone")? {
                PeerEvent::Answer(answer) => send(&mut socket, ClientCommand::VoiceAnswer { session, answer }).await?,
                PeerEvent::KeyframeRequested => { println!("keyframe requested"); keyframe.store(true, Ordering::Relaxed); }
                PeerEvent::Media { video: false, .. } => {
                    heard += 1;
                    if heard % 50 == 1 { println!("voice packets received: {heard}"); }
                }
                PeerEvent::Media { video: true, frame, .. } => {
                    if let Err(e) = decoder.decode(&frame.data, frame.time) { println!("decode: {e}"); }
                }
                PeerEvent::Closed(reason) => bail!("media closed: {reason}"),
                _ => {}
            },
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
    Ok(())
}

fn share(peer: &UnboundedSender<PeerCommand>, codec: Codec, keyframe: &AtomicBool) -> Result<()> {
    let (width, height, fps) = (1280u32, 720u32, 30u32);
    let config = EncoderConfig { width, height, fps, bitrate: 3_000_000 };
    let to_peer = peer.clone();
    let mut encoder = Encoder::new(codec, config, move |p| {
        let _ = to_peer.send(PeerCommand::Video(EncodedFrame { time: p.time, data: p.data }));
    })?;
    let start = Instant::now();
    for n in 0.. {
        let time = n * u64::from(90_000 / fps);
        encoder.encode(&test_picture(width, height, n)?, time, keyframe.swap(false, Ordering::Relaxed))?;
        sleep_until(start + Duration::from_secs(n + 1) / fps);
    }
    Ok(())
}

/// A quiet 220 Hz tone, on for two seconds and off for two.
fn hum(peer: &UnboundedSender<PeerCommand>) -> Result<()> {
    let mut opus = opus::Encoder::new(48_000, opus::Channels::Mono, opus::Application::Audio)?;
    let start = Instant::now();
    for n in 0u64.. {
        if n / 100 % 2 == 0 {
            let tone = |i| ((n * 960 + i) as f64 * 220.0 * std::f64::consts::TAU / 48_000.0).sin() as f32 * 0.02;
            let pcm: Vec<f32> = (0..960).map(tone).collect();
            let data = opus.encode_vec_float(&pcm, 1275)?.into();
            if peer.send(PeerCommand::Audio(EncodedFrame { time: n * 960, data })).is_err() {
                return Ok(());
            }
        }
        sleep_until(start + Duration::from_millis(20 * (n + 1)));
    }
    Ok(())
}

fn sleep_until(at: Instant) {
    std::thread::sleep(at.saturating_duration_since(Instant::now()));
}

/// Red, green, blue and grey bars with a white block moving across.
fn test_picture(width: u32, height: u32, n: u64) -> Result<Frame> {
    const BARS: [[u8; 4]; 4] = [[40, 40, 210, 255], [60, 180, 60, 255], [210, 80, 50, 255], [90, 90, 90, 255]];
    let block = (n as u32 * 8) % width;
    let mut data = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let white = (block..block + 80).contains(&x) && (height / 2 - 40..height / 2 + 40).contains(&y);
            data.extend(if white { [255; 4] } else { BARS[(x * 4 / width) as usize] });
        }
    }
    Ok(Frame::bgra(width, height, width * 4, data)?)
}
