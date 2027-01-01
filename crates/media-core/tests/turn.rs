use std::net::SocketAddr;
use std::time::Duration;

use sleep_media_core::bind_udp;
use sleep_media_core::turn::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn open(users: &Users, target: &tokio::net::UdpSocket, password: &str) -> Relay {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let announced: SocketAddr = "192.0.2.1:8081".parse().unwrap();
    tokio::spawn(serve(listener, users.clone(), vec![announced], target.local_addr().unwrap()));
    Relay::open(vec![address], "ann".into(), password.into(), vec![announced.ip()])
}

#[tokio::test]
async fn only_the_media_port_can_be_reached() {
    let bind = || tokio::net::UdpSocket::bind("127.0.0.1:0");
    let (target, other) = (bind().await.unwrap(), bind().await.unwrap());
    let users = Users::default();
    let ticket = users.admit("ann".into(), "secret".into());
    let mut relay = open(&users, &target, "secret").await;
    assert!(matches!(relay.receive().await, Some(Incoming::Ready { .. })));

    let (announced, foreign) = ("192.0.2.1:8081".parse().unwrap(), other.local_addr().unwrap());
    let mut buffer = [0; 2048];
    // Large and odd sizes, too. The first datagrams are lost while the
    // permission is asked for.
    let data = vec![5; 1201];
    let (n, from) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            relay.send(foreign, vec![6]);
            relay.send(announced, data.clone());
            let wait = tokio::time::timeout(Duration::from_millis(50), target.recv_from(&mut buffer));
            if let Ok(received) = wait.await {
                return received.unwrap();
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(buffer[..n], data);
    target.send_to(&[9; 1199], from).await.unwrap();
    let Some(Incoming::Data { peer, data }) = relay.receive().await else { panic!("no answer") };
    assert_eq!((peer, data), (announced, vec![9; 1199]));
    for _ in 0..5 {
        relay.send(foreign, vec![6]);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(other.try_recv_from(&mut buffer).is_err());
    drop(ticket);
}

#[tokio::test]
async fn a_password_is_good_for_one_call_only() {
    let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let users = Users::default();
    let guess = async {
        let _ticket = users.admit("ann".into(), "secret".into());
        open(&users, &target, "guess").await.receive().await.is_none()
    };
    let after = async {
        let users = Users::default();
        drop(users.admit("ann".into(), "secret".into()));
        open(&users, &target, "secret").await.receive().await.is_none()
    };
    // At once: whoever is refused is made to wait.
    assert_eq!(tokio::join!(guess, after), (true, true));
}

/// As many datagrams as a large keyframe has, at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_keyframe_arrives_whole() {
    const COUNT: usize = 1000;
    let target = bind_udp("127.0.0.1:0".parse().unwrap()).unwrap();
    let users = Users::default();
    let _ticket = users.admit("ann".into(), "secret".into());
    let mut relay = open(&users, &target, "secret").await;
    assert!(matches!(relay.receive().await, Some(Incoming::Ready { .. })));
    let announced = "192.0.2.1:8081".parse().unwrap();
    let mut buffer = [0; 2048];
    let from = loop {
        relay.send(announced, vec![0]);
        let wait = tokio::time::timeout(Duration::from_millis(50), target.recv_from(&mut buffer));
        if let Ok(received) = wait.await {
            break received.unwrap().1;
        }
    };
    let limit = Duration::from_secs(3);
    for _ in 0..COUNT {
        relay.send(announced, vec![1; 1200]);
    }
    let mut up = 0;
    while up < COUNT
        && let Ok(Ok((n, _))) = tokio::time::timeout(limit, target.recv_from(&mut buffer)).await
    {
        up += usize::from(n == 1200);
    }
    for _ in 0..COUNT {
        target.send_to(&[2; 1200], from).await.unwrap();
    }
    let mut down = 0;
    while down < COUNT
        && let Ok(Some(Incoming::Data { .. })) = tokio::time::timeout(limit, relay.receive()).await
    {
        down += 1;
    }
    assert_eq!((up, down), (COUNT, COUNT));
}

/// One at a time: none may wait for the next one.
#[tokio::test]
async fn datagrams_of_any_size_arrive_at_once() {
    let target = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let users = Users::default();
    let _ticket = users.admit("ann".into(), "secret".into());
    let mut relay = open(&users, &target, "secret").await;
    assert!(matches!(relay.receive().await, Some(Incoming::Ready { .. })));
    let announced = "192.0.2.1:8081".parse().unwrap();
    let mut buffer = [0; 2048];
    let from = loop {
        relay.send(announced, vec![0; 100]);
        let wait = tokio::time::timeout(Duration::from_millis(50), target.recv_from(&mut buffer));
        if let Ok(received) = wait.await {
            break received.unwrap().1;
        }
    };
    let limit = Duration::from_millis(100);
    let (mut up, mut down) = (vec![], vec![]);
    for size in 1..70usize {
        relay.send(announced, vec![1; size]);
        let got = tokio::time::timeout(limit, target.recv_from(&mut buffer)).await;
        if !matches!(got, Ok(Ok((n, _))) if n == size) {
            up.push(size);
        }
        target.send_to(&vec![2; size], from).await.unwrap();
        let got = tokio::time::timeout(limit, relay.receive()).await;
        if !matches!(got, Ok(Some(Incoming::Data { data, .. })) if data.len() == size) {
            down.push(size);
        }
    }
    assert_eq!((up, down), (vec![], vec![]));
}

/// Something that speaks to the relay without our client.
async fn raw() -> tokio::net::TcpStream {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, Users::default(), vec![], "127.0.0.1:9".parse().unwrap()));
    let stream = tokio::net::TcpStream::connect(address).await.unwrap();
    stream.set_nodelay(true).unwrap();
    stream
}

/// TCP may deliver a message in any pieces, and two of them at once.
#[tokio::test]
async fn messages_are_understood_however_they_are_cut() {
    // A STUN binding request without attributes.
    let request = [&[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42][..], &[7; 12]].concat();
    let mut stream = raw().await;
    let answer = async |stream: &mut tokio::net::TcpStream| {
        let mut header = [0; 20];
        stream.read_exact(&mut header).await.unwrap();
        // Success, and to this request.
        assert_eq!((&header[..2], &header[8..]), (&[1, 1][..], &[7; 12][..]));
        let mut body = vec![0; u16::from_be_bytes([header[2], header[3]]).into()];
        stream.read_exact(&mut body).await.unwrap();
    };
    let talk = async {
        for byte in &request {
            stream.write_all(&[*byte]).await.unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        answer(&mut stream).await;
        stream.write_all(&request.repeat(2)).await.unwrap();
        answer(&mut stream).await;
        answer(&mut stream).await;
    };
    tokio::time::timeout(Duration::from_secs(5), talk).await.unwrap();
}

#[tokio::test]
async fn whoever_speaks_something_else_is_disconnected() {
    // Another protocol, and a message that is far too long.
    for nonsense in [&b"GET / HTTP/1.1"[..], &[0, 1, 0xff, 0xfc]] {
        let mut stream = raw().await;
        stream.write_all(nonsense).await.unwrap();
        // At once, and not only because it has not signed in.
        let closed = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut [0; 16])).await.unwrap();
        assert!(matches!(closed, Ok(0) | Err(_)));
    }
}
