use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcError};
use tokio::net::UdpSocket;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tracing::{debug, warn};

use crate::turn::{Incoming, Relay};
use crate::{AUDIO_CLOCK, DATAGRAM, MAX_TICK, PreciseTimers, VIDEO_CLOCK, bind_udp, local_ip_towards, rtc_config};

#[derive(Debug, thiserror::Error)]
pub enum PeerError {
    #[error("socket: {0}")]
    Io(#[from] std::io::Error),
    #[error("webrtc: {0}")]
    Rtc(#[from] RtcError),
    #[error("bad SDP: {0}")]
    Sdp(String),
    #[error("no usable local address")]
    NoAddress,
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    /// Position on the media clock (48 kHz audio, 90 kHz video).
    pub time: u64,
    pub data: Arc<[u8]>,
}

/// A direct connection takes a few round trips. After that, a relay is tried
/// as well; ICE keeps preferring the direct one. DTLS repeats its first message
/// after a second, and the repeated handshake then stalls for several more: the
/// relay has to be ready before that.
const RELAY_AFTER: Duration = Duration::from_millis(300);

#[derive(Debug)]
pub enum PeerCommand {
    /// A TURN server to use if there is no direct connection.
    Turn {
        addresses: Vec<SocketAddr>,
        username: String,
        password: String,
    },
    /// The server's answer to our initial offer.
    Answer(String),
    /// A server-side renegotiation; produces [`PeerEvent::Answer`].
    Offer(String),
    Audio(EncodedFrame),
    Video(EncodedFrame),
    /// The sound of our screen.
    ScreenSound(EncodedFrame),
    /// Clips that go beside the voice.
    Sounds(EncodedFrame),
    /// Bitrate the shared screen would like to reach, with its sound; 0 when not
    /// sharing.
    DesiredScreenBitrate(u64),
    /// Ask the sender behind an incoming video track for a keyframe.
    RequestKeyframe(String),
    Close,
}

#[derive(Debug)]
pub enum PeerEvent {
    Connected,
    Answer(String),
    Media {
        mid: String,
        video: bool,
        frame: EncodedFrame,
        contiguous: bool,
        keyframe: bool,
    },
    /// A viewer needs a keyframe from our encoder.
    KeyframeRequested,
    /// Estimated uplink capacity, bits per second.
    Bandwidth(u64),
    /// What the slowest viewer of our screen can take, bits per second.
    ViewerLimit(u64),
    Closed(String),
}

/// The client's single connection to the SFU. Sends a microphone, a screen, the
/// sound of that screen, and clips; receives whatever the server offers later.
pub struct Peer {
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    pending: Option<SdpPendingOffer>,
    audio: Mid,
    video: Mid,
    screen_sound: Mid,
    sounds: Mid,
    /// When to open a relay, and to which server.
    fallback: Option<(Instant, PeerCommand)>,
    relay: Option<Relay>,
    /// Where the server can be reached; a relay needs to know in advance.
    remote: Vec<IpAddr>,
    /// Our address at the relay.
    relayed: Option<SocketAddr>,
    /// For sending, and for the sound of the same call.
    _timers: PreciseTimers,
}

impl Peer {
    /// `server` is any address of the server; it only selects the interface.
    pub fn connect(server: SocketAddr) -> Result<(Self, String), PeerError> {
        let ip = local_ip_towards(server)?;
        // Binding the interface address (not the wildcard) makes the kernel's
        // source address match the ICE candidate exactly.
        let socket = bind_udp(SocketAddr::new(ip, 0))?;
        let local = socket.local_addr()?;

        let mut rtc = rtc_config().enable_bwe(Some(Bitrate::mbps(2))).build(Instant::now());
        let candidate = Candidate::host(local, "udp").map_err(|_| PeerError::NoAddress)?;
        rtc.add_local_candidate(candidate).ok_or(PeerError::NoAddress)?;

        let mut api = rtc.sdp_api();
        let audio = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        let video = api.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
        // The server tells audio tracks apart by their order: the voice, the sound of
        // the screen, clips.
        let screen_sound = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        let sounds = api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
        let (offer, pending) = api.apply().ok_or_else(|| PeerError::Sdp("empty offer".into()))?;
        let offer = offer.to_sdp_string();
        let peer = Self {
            rtc,
            socket,
            local,
            pending: Some(pending),
            audio,
            video,
            screen_sound,
            sounds,
            fallback: None,
            relay: None,
            remote: vec![],
            relayed: None,
            _timers: PreciseTimers::new(),
        };
        Ok((peer, offer))
    }

    /// Drives the connection until it closes. Always ends with `Closed`.
    pub async fn run(mut self, mut commands: UnboundedReceiver<PeerCommand>, events: UnboundedSender<PeerEvent>) {
        let reason = match self.drive(&mut commands, &events).await {
            Ok(reason) => reason.to_string(),
            Err(e) => e.to_string(),
        };
        let _ = events.send(PeerEvent::Closed(reason));
    }

    async fn drive(
        &mut self,
        commands: &mut UnboundedReceiver<PeerCommand>,
        events: &UnboundedSender<PeerEvent>,
    ) -> Result<&'static str, PeerError> {
        let mut buf = [0u8; DATAGRAM];
        loop {
            let timeout = loop {
                match self.rtc.poll_output()? {
                    Output::Timeout(t) => break t,
                    Output::Transmit(t) if Some(t.source) == self.relayed => {
                        if let Some(relay) = &self.relay {
                            relay.send(t.destination, t.contents.to_vec());
                        }
                    }
                    Output::Transmit(t) => {
                        if let Err(e) = self.socket.send_to(&t.contents, t.destination).await {
                            debug!("udp send to {}: {e}", t.destination);
                        }
                    }
                    Output::Event(Event::IceConnectionStateChange(IceConnectionState::Disconnected)) => {
                        return Ok("connection lost");
                    }
                    Output::Event(e) => {
                        if let Some(e) = translate(e)
                            && events.send(e).is_err()
                        {
                            return Ok("closed");
                        }
                    }
                }
            };
            if !self.rtc.is_alive() {
                return Ok("connection closed");
            }

            self.fall_back();
            let deadline = timeout.min(Instant::now() + MAX_TICK);
            tokio::select! {
                // Commands first: our own voice must not wait behind inbound bursts.
                biased;
                command = commands.recv() => match command {
                    None | Some(PeerCommand::Close) => {
                        self.rtc.disconnect();
                        return Ok("closed");
                    }
                    Some(c) => {
                        if let Some(answer) = self.command(c)? {
                            let _ = events.send(PeerEvent::Answer(answer));
                        }
                    }
                },
                received = self.socket.recv_from(&mut buf) => match received {
                    Ok((n, source)) => {
                        if let Ok(contents) = buf[..n].try_into() {
                            let packet = Receive { proto: Protocol::Udp, source, destination: self.local, contents };
                            self.rtc.handle_input(Input::Receive(Instant::now(), packet))?;
                        }
                    }
                    // Windows reports ICMP "port unreachable" here; ICE handles loss.
                    Err(e) => debug!("udp recv: {e}"),
                },
                incoming = receive(&mut self.relay) => match incoming {
                    Some(Incoming::Ready { relayed, local }) => {
                        if let Ok(c) = Candidate::relayed(relayed, local, "udp") {
                            self.rtc.add_local_candidate(c);
                            self.relayed = Some(relayed);
                        }
                    }
                    Some(Incoming::Data { peer, data }) => {
                        if let (Ok(contents), Some(destination)) = (data.as_slice().try_into(), self.relayed) {
                            let packet = Receive { proto: Protocol::Udp, source: peer, destination, contents };
                            self.rtc.handle_input(Input::Receive(Instant::now(), packet))?;
                        }
                    }
                    None => self.relay = None,
                },
                _ = tokio::time::sleep_until(deadline.into()) => {
                    self.rtc.handle_input(Input::Timeout(Instant::now()))?;
                }
            }
        }
    }

    fn fall_back(&mut self) {
        if self.rtc.is_connected() {
            self.fallback = None;
        }
        if let Some((_, PeerCommand::Turn { addresses, username, password })) =
            self.fallback.take_if(|(at, _)| *at <= Instant::now())
        {
            self.relay = Some(Relay::open(addresses, username, password, self.remote.clone()));
        }
    }

    fn command(&mut self, command: PeerCommand) -> Result<Option<String>, PeerError> {
        let sdp_error = |e: &dyn std::fmt::Display| PeerError::Sdp(e.to_string());
        match command {
            PeerCommand::Turn { .. } => self.fallback = Some((Instant::now() + RELAY_AFTER, command)),
            PeerCommand::Answer(sdp) => {
                let answer = SdpAnswer::from_sdp_string(&sdp).map_err(|e| sdp_error(&e))?;
                self.remote = candidates(&sdp);
                if let Some(pending) = self.pending.take() {
                    self.rtc.sdp_api().accept_answer(pending, answer)?;
                }
            }
            PeerCommand::Offer(sdp) => {
                let offer = SdpOffer::from_sdp_string(&sdp).map_err(|e| sdp_error(&e))?;
                return Ok(Some(self.rtc.sdp_api().accept_offer(offer)?.to_sdp_string()));
            }
            PeerCommand::Audio(frame) => self.write(self.audio, AUDIO_CLOCK, frame),
            PeerCommand::Video(frame) => self.write(self.video, VIDEO_CLOCK, frame),
            PeerCommand::ScreenSound(frame) => self.write(self.screen_sound, AUDIO_CLOCK, frame),
            PeerCommand::Sounds(frame) => self.write(self.sounds, AUDIO_CLOCK, frame),
            PeerCommand::DesiredScreenBitrate(bps) => {
                // 128 kbit/s on top for the voice and clips.
                self.rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::from(bps + 128_000));
            }
            PeerCommand::RequestKeyframe(mid) => {
                if let Some(mut w) = self.rtc.writer(Mid::from(mid.as_str())) {
                    let _ = w.request_keyframe(None, KeyframeRequestKind::Pli);
                }
            }
            PeerCommand::Close => {}
        }
        Ok(None)
    }

    fn write(&mut self, mid: Mid, clock: u32, frame: EncodedFrame) {
        // Before the handshake completes there is nobody to send to.
        if !self.rtc.is_connected() {
            return;
        }
        let Some(writer) = self.rtc.writer(mid) else { return };
        let Some(pt) = writer.payload_params().next().map(|p| p.pt()) else { return };
        let Some(clock) = Frequency::new(clock) else { return };
        if let Err(e) = writer.write(pt, Instant::now(), MediaTime::new(frame.time, clock), frame.data) {
            warn!("media write: {e}");
        }
    }
}

/// `a=candidate:<foundation> <component> <transport> <priority> <address> …`
fn candidates(sdp: &str) -> Vec<IpAddr> {
    let lines = sdp.lines().filter_map(|l| l.strip_prefix("a=candidate:"));
    let mut found: Vec<_> = lines.filter_map(|l| l.split(' ').nth(4)?.parse().ok()).collect();
    found.sort();
    found.dedup();
    found
}

/// Waits forever without a relay.
async fn receive(relay: &mut Option<Relay>) -> Option<Incoming> {
    match relay {
        Some(relay) => relay.receive().await,
        None => std::future::pending().await,
    }
}

fn translate(event: Event) -> Option<PeerEvent> {
    Some(match event {
        Event::Connected => PeerEvent::Connected,
        Event::MediaData(d) => PeerEvent::Media {
            mid: d.mid.to_string(),
            video: d.params.spec().codec.is_video(),
            contiguous: d.contiguous,
            keyframe: d.is_keyframe(),
            frame: EncodedFrame { time: d.time.numer(), data: d.data },
        },
        Event::KeyframeRequest(_) => PeerEvent::KeyframeRequested,
        Event::EgressBitrateEstimate(BweKind::Twcc { estimate, .. }) => PeerEvent::Bandwidth(estimate.as_u64()),
        Event::EgressBitrateEstimate(BweKind::Remb { estimate, .. }) => PeerEvent::ViewerLimit(estimate.as_u64()),
        _ => return None,
    })
}
