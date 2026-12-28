use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcError};
use tokio::net::UdpSocket;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tracing::{debug, warn};

use crate::{AUDIO_CLOCK, DATAGRAM, MAX_TICK, VIDEO_CLOCK, bind_udp, local_ip_towards, rtc_config};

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

#[derive(Debug)]
pub enum PeerCommand {
    /// The server's answer to our initial offer.
    Answer(String),
    /// A server-side renegotiation; produces [`PeerEvent::Answer`].
    Offer(String),
    Audio(EncodedFrame),
    Video(EncodedFrame),
    /// Bitrate the video encoder would like to reach; 0 when not sharing.
    DesiredVideoBitrate(u64),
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
    Closed(String),
}

/// The client's single connection to the SFU. Sends one microphone and one
/// screen track; receives whatever the server offers later.
pub struct Peer {
    rtc: Rtc,
    socket: UdpSocket,
    local: SocketAddr,
    pending: Option<SdpPendingOffer>,
    audio: Mid,
    video: Mid,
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
        let (offer, pending) = api.apply().ok_or_else(|| PeerError::Sdp("empty offer".into()))?;
        let offer = offer.to_sdp_string();
        Ok((Self { rtc, socket, local, pending: Some(pending), audio, video }, offer))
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
                _ = tokio::time::sleep_until(deadline.into()) => {
                    self.rtc.handle_input(Input::Timeout(Instant::now()))?;
                }
            }
        }
    }

    fn command(&mut self, command: PeerCommand) -> Result<Option<String>, PeerError> {
        let sdp_error = |e: &dyn std::fmt::Display| PeerError::Sdp(e.to_string());
        match command {
            PeerCommand::Answer(sdp) => {
                let answer = SdpAnswer::from_sdp_string(&sdp).map_err(|e| sdp_error(&e))?;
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
            PeerCommand::DesiredVideoBitrate(bps) => {
                // 64 kbit/s on top for the voice track.
                self.rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::from(bps + 64_000));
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
        _ => return None,
    })
}
