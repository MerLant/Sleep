use std::net::SocketAddr;
use std::time::Duration;

use sleep_client::network::*;

#[test]
fn server_addresses() {
    assert_eq!(parse_server("chat.example.org").unwrap().as_str(), "https://chat.example.org/");
    assert_eq!(parse_server(" http://10.0.0.2:8080/ ").unwrap().port(), Some(8080));
    assert!(parse_server("ftp://x").is_err());
    assert!(parse_server("").is_err());
    let ok = |s: &str| check_transport(&parse_server(s).unwrap()).is_ok();
    assert!(ok("http://localhost:8080") && ok("http://192.168.1.5") && ok("chat.example.org"));
    assert!(!ok("http://chat.example.org") && !ok("http://8.8.8.8"));
}

#[test]
fn media_prefers_ipv4() {
    let v4: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let v6: SocketAddr = "[::1]:8080".parse().unwrap();
    assert_eq!(media_address(vec![v6, v4]), Some(v4));
    assert_eq!(media_address(vec![v6]), Some(v6));
    assert_eq!(media_address(vec![]), None);
}

#[test]
fn failing_attempts_get_rarer() {
    let mut pause = Duration::ZERO;
    let seconds: Vec<u64> = (0..7)
        .map(|_| {
            pause = next_pause(pause, None);
            pause.as_secs()
        })
        .collect();
    assert_eq!(seconds, [1, 2, 4, 8, 16, 30, 30]);
    // Up for a moment only is still failing; a real call starts over.
    assert_eq!(next_pause(pause, Some(Duration::from_secs(2))).as_secs(), 30);
    assert_eq!(next_pause(pause, Some(Duration::from_secs(60))).as_secs(), 1);
}
