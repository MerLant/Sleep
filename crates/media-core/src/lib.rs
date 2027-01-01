//! WebRTC plumbing shared by the SFU and the desktop client: codec setup,
//! the UDP socket, and the client side of a media session ([`Peer`]), and
//! the relay for networks without UDP ([`turn`]).

mod peer;
mod timers;
pub mod turn;

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Once;
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};
use str0m::{Rtc, RtcConfig};
use tokio::net::UdpSocket;

pub use peer::{EncodedFrame, Peer, PeerCommand, PeerError, PeerEvent};
pub use str0m;
pub use str0m::format::Codec;
pub use str0m::media::Mid;
pub use timers::PreciseTimers;

pub const AUDIO_CLOCK: u32 = 48_000;
pub const VIDEO_CLOCK: u32 = 90_000;

/// Constrained High, level 5.2: the lowest H.264 level that covers 4K60.
const H264_PROFILE: u32 = 0x640c34;

/// Both ends are ours and offer all codecs that they can cut into packets. Who sends chooses one;
/// nobody transcodes.
pub fn rtc_config() -> RtcConfig {
    static CRYPTO: Once = Once::new();
    CRYPTO.call_once(|| {
        str0m::crypto::from_feature_flags().install_process_default();
    });

    let mut config = Rtc::builder()
        .clear_codecs()
        .enable_opus(true, false)
        // Both must exceed the packet count of the largest keyframe; a 4K one
        // reaches ~1.5 MB, i.e. about 1300 packets.
        .set_reordering_size_video(2048)
        .set_send_buffer_video(4096);
    let codecs = config.codec_config();
    // The default of H.265 is at 102.
    codecs.add_h264(127.into(), Some(121.into()), true, H264_PROFILE);
    codecs.enable_h265(true);
    codecs.enable_h266(true);
    codecs.enable_vp8(true);
    codecs.enable_vp9(true);
    codecs.enable_av1(true);
    config
}

/// Default kernel buffers are smaller than one 4K keyframe.
const SOCKET_BUFFER: usize = 4 * 1024 * 1024;

/// Binds without touching tokio. `UdpSocket::from_std` must then be called on
/// the runtime that will do the I/O.
pub fn bind_udp_std(addr: SocketAddr) -> io::Result<std::net::UdpSocket> {
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    // Best effort: the OS may cap or refuse the size.
    for size in [SOCKET_BUFFER, SOCKET_BUFFER / 4] {
        if socket.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    for size in [SOCKET_BUFFER, SOCKET_BUFFER / 4] {
        if socket.set_send_buffer_size(size).is_ok() {
            break;
        }
    }
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// Binds on the current runtime.
pub fn bind_udp(addr: SocketAddr) -> io::Result<UdpSocket> {
    UdpSocket::from_std(bind_udp_std(addr)?)
}

/// The local address the OS would use to reach `remote`. Sends no packets.
pub fn local_ip_towards(remote: SocketAddr) -> io::Result<IpAddr> {
    let any: SocketAddr = if remote.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { ([0u16; 8], 0).into() };
    let socket = std::net::UdpSocket::bind(any)?;
    socket.connect(remote)?;
    Ok(socket.local_addr()?.ip())
}

/// Upper bound on any sleep in a media loop, so a mis-reported far timeout
/// can never stall it.
pub const MAX_TICK: Duration = Duration::from_millis(100);

/// Largest datagram we ever expect; WebRTC stays below the Ethernet MTU.
pub const DATAGRAM: usize = 2048;
