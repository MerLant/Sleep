//! The rules by which servers are reached: where they are, and how often to try.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use sleep_i18n::t;
use sleep_media_core::local_ip_towards;
use url::Url;

/// Accepts "host", "host:port" or a full URL. A bare host means HTTPS.
pub fn parse_server(input: &str) -> Result<Url> {
    let input = input.trim().trim_end_matches('/');
    let full = if input.contains("://") { input.to_owned() } else { format!("https://{input}") };
    let url = Url::parse(&full).context(t("error.invalid_server"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        bail!("{}", t("error.invalid_server"));
    }
    Ok(url)
}

/// Plain HTTP exposes the password, so it is allowed for this machine only,
/// unless the user typed `http://` for a private network address.
pub fn check_transport(url: &Url) -> Result<()> {
    let private = match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost" || d.ends_with(".local"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unique_local(),
        None => false,
    };
    if url.scheme() == "http" && !private {
        bail!("{}", t("error.https_required"));
    }
    Ok(())
}

/// The pause before rejoining. A call that worked for a while is resumed
/// quickly; failing attempts, each of which opens the audio devices, get
/// rarer.
pub fn next_pause(previous: Duration, lasted: Option<Duration>) -> Duration {
    const FIRST: Duration = Duration::from_secs(1);
    if lasted.is_some_and(|l| l > Duration::from_secs(10)) {
        return FIRST;
    }
    (previous * 2).clamp(FIRST, Duration::from_secs(30))
}

/// Which of the server's addresses to use for media. A server listens on IPv4
/// unless configured otherwise, while `localhost` often means `::1` first.
pub fn media_address(mut found: Vec<SocketAddr>) -> Option<SocketAddr> {
    found.sort_by_key(SocketAddr::is_ipv6);
    let reachable = found.iter().copied().find(|a| local_ip_towards(*a).is_ok());
    reachable.or(found.first().copied())
}
