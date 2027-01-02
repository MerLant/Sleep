//! The whole server over real HTTP, WebSocket and UDP.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Method, StatusCode};
use serde_json::{Value, json};
use sleep_media_core::{Codec as Rtc, EncodedFrame, Mid, Peer, PeerCommand, PeerEvent};
use sleep_protocol::*;
use sleep_server::{Config, Media, Server};
use tokio::net::TcpStream;
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{Message as Ws, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const LIMIT: Duration = Duration::from_secs(10);

struct Rig {
    server: Server,
    http: Client,
    _dir: tempfile::TempDir,
}

struct Socket(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Socket {
    async fn send(&mut self, command: &ClientCommand) {
        self.0.send(Ws::text(serde_json::to_string(command).unwrap())).await.unwrap();
    }

    async fn next(&mut self) -> Option<ServerEvent> {
        loop {
            match timeout(LIMIT, self.0.next()).await.expect("no event in time") {
                Some(Ok(Ws::Text(t))) => return Some(serde_json::from_str(&t).unwrap()),
                Some(Ok(Ws::Close(_))) | None | Some(Err(_)) => return None,
                Some(Ok(_)) => {}
            }
        }
    }

    async fn until<T>(&mut self, mut pick: impl FnMut(ServerEvent) -> Option<T>) -> T {
        loop {
            if let Some(found) = pick(self.next().await.expect("socket closed")) {
                return found;
            }
        }
    }
}

impl Rig {
    async fn new() -> Self {
        Self::with_media(Media { listen: "127.0.0.1:0".parse().unwrap(), public_ips: vec![], turn: None }).await
    }

    async fn with_media(media: Media) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let config = Config { listen: any, database: dir.path().join("t.db"), media, ..Config::default() };
        Self { server: Server::start(config).await.unwrap(), http: Client::new(), _dir: dir }
    }

    async fn call(&self, method: Method, path: &str, token: &str, body: Value) -> (StatusCode, Value) {
        let url = format!("http://{}/api/v1{path}", self.server.addr);
        let r = self.http.request(method, url).bearer_auth(token).json(&body).send().await.unwrap();
        (r.status(), serde_json::from_slice(&r.bytes().await.unwrap()).unwrap_or(Value::Null))
    }

    async fn register(&self, name: &str, invite: Option<&str>) -> (StatusCode, String) {
        let body = json!({ "username": name, "password": "password-1", "invite": invite });
        let (status, body) = self.call(Method::POST, "/auth/register", "", body).await;
        (status, body["token"].as_str().unwrap_or_default().to_owned())
    }

    /// Owner `ann` and member `bob`.
    async fn two_users(&self) -> (String, String) {
        let (_, ann) = self.register("ann", None).await;
        let (_, invite) = self.call(Method::POST, "/invites", &ann, Value::Null).await;
        let (status, bob) = self.register("bob", invite["code"].as_str()).await;
        assert_eq!(status, StatusCode::OK);
        (ann, bob)
    }

    async fn socket(&self, token: &str) -> Socket {
        let mut request = format!("ws://{}/api/v1/ws", self.server.addr).into_client_request().unwrap();
        request.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        Socket(tokio_tungstenite::connect_async(request).await.unwrap().0)
    }
}

#[tokio::test]
async fn accounts_and_permissions() {
    let rig = Rig::new().await;
    let (ann, bob) = rig.two_users().await;

    assert_eq!(rig.register("eve", None).await.0, StatusCode::FORBIDDEN);
    assert_eq!(rig.call(Method::GET, "/me", "bogus", Value::Null).await.0, StatusCode::UNAUTHORIZED);

    let voice = json!({ "name": "den", "kind": "voice" });
    assert_eq!(rig.call(Method::POST, "/channels", &bob, voice.clone()).await.0, StatusCode::FORBIDDEN);
    assert_eq!(rig.call(Method::POST, "/invites", &bob, Value::Null).await.0, StatusCode::FORBIDDEN);
    assert_eq!(
        rig.call(Method::PATCH, "/users/1/role", &bob, json!({ "role": "member" })).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(rig.call(Method::PATCH, "/users/2/role", &ann, json!({ "role": "admin" })).await.0, StatusCode::OK);
    assert_eq!(rig.call(Method::POST, "/channels", &bob, voice).await.0, StatusCode::OK);

    // Ann's message: Bob may not edit it, but as an admin may delete it.
    let (_, m) = rig.call(Method::POST, "/channels/1/messages", &ann, json!({ "content": " hi " })).await;
    assert_eq!(m["content"], "hi");
    let path = format!("/messages/{}", m["id"]);
    assert_eq!(rig.call(Method::PATCH, &path, &bob, json!({ "content": "x" })).await.0, StatusCode::FORBIDDEN);
    assert_eq!(rig.call(Method::DELETE, &path, &bob, Value::Null).await.0, StatusCode::NO_CONTENT);
    let blank = json!({ "content": "  " });
    assert_eq!(rig.call(Method::POST, "/channels/1/messages", &ann, blank).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn password_guessing_is_throttled() {
    let rig = Rig::new().await;
    rig.register("ann", None).await;
    let guess = json!({ "username": "ann", "password": "nope-nope" });
    let mut last = StatusCode::OK;
    for _ in 0..11 {
        last = rig.call(Method::POST, "/auth/login", "", guess.clone()).await.0;
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn events_presence_and_logout() {
    let rig = Rig::new().await;
    let (ann, bob) = rig.two_users().await;
    let mut a = rig.socket(&ann).await;
    let Some(ServerEvent::Ready { me, users, channels, .. }) = a.next().await else { panic!("Ready comes first") };
    assert_eq!((me, users.len(), channels.len()), (UserId(1), 2, 2));

    let mut b = rig.socket(&bob).await;
    a.until(|e| matches!(e, ServerEvent::Presence { user_id: UserId(2), online: true }).then_some(())).await;
    rig.call(Method::POST, "/channels/1/messages", &ann, json!({ "content": "hello" })).await;
    let m = b.until(|e| if let ServerEvent::MessageCreated { message } = e { Some(message) } else { None }).await;
    assert_eq!((m.content.as_str(), m.author_id), ("hello", UserId(1)));

    assert_eq!(rig.call(Method::POST, "/auth/logout", &bob, Value::Null).await.0, StatusCode::NO_CONTENT);
    while b.next().await.is_some() {}
    a.until(|e| matches!(e, ServerEvent::Presence { user_id: UserId(2), online: false }).then_some(())).await;
    assert_eq!(rig.call(Method::GET, "/me", &bob, Value::Null).await.0, StatusCode::UNAUTHORIZED);
}

/// Joins the lounge and services signalling until the test ends.
async fn join_voice(
    rig: &Rig,
    token: &str,
) -> (tokio::sync::mpsc::UnboundedSender<PeerCommand>, tokio::sync::mpsc::UnboundedReceiver<PeerEvent>, Mid) {
    let mut socket = rig.socket(token).await;
    let (peer, offer, mid) = Peer::connect(rig.server.addr).unwrap();
    let voice =
        TrackSpec { group: None, name: "voice".into(), codec: Codec::Opus, on_request: false, note: String::new() };
    let tracks = [(mid.to_string(), voice)].into();
    socket.send(&ClientCommand::VoiceJoin { channel_id: ChannelId(2), offer, tracks }).await;
    let (session, answer, turn) = socket
        .until(|e| match e {
            ServerEvent::VoiceJoined { session, answer, turn, .. } => Some((session, answer, turn)),
            _ => None,
        })
        .await;
    let (tx, commands) = unbounded_channel();
    let (event_tx, mut events) = unbounded_channel();
    let (out, media) = unbounded_channel();
    tx.send(PeerCommand::Answer(answer)).unwrap();
    if let Some(Turn { addresses, username, password }) = turn {
        // The announced address does not exist; this is where it would lead.
        let addresses = addresses.iter().map(|a| SocketAddr::new([127, 0, 0, 1].into(), a.port())).collect();
        tx.send(PeerCommand::Turn { addresses, username, password }).unwrap();
    }
    tokio::spawn(peer.run(commands, event_tx));
    let to_peer = tx.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                e = socket.0.next() => {
                    let Some(Ok(message)) = e else { return };
                    if let Ws::Text(t) = message
                        && let Ok(ServerEvent::VoiceOffer { offer, .. }) = serde_json::from_str(&t)
                    {
                        let _ = to_peer.send(PeerCommand::Offer(offer));
                    }
                }
                e = events.recv() => match e {
                    Some(PeerEvent::Answer(answer)) => socket.send(&ClientCommand::VoiceAnswer { session, answer }).await,
                    Some(e) => { let _ = out.send(e); }
                    None => return,
                }
            }
        }
    });
    (tx, media, mid)
}

#[tokio::test(flavor = "multi_thread")]
async fn voice_end_to_end() {
    hear_each_other(Rig::new().await).await;
}

/// The media port is announced at an address that leads nowhere, as if a
/// firewall dropped all UDP: only the relay can reach it.
#[tokio::test(flavor = "multi_thread")]
async fn voice_without_udp() {
    let any = "127.0.0.1:0".parse().unwrap();
    let media = Media { listen: any, public_ips: vec![[192, 0, 2, 1].into()], turn: Some(any) };
    let rig = Rig::with_media(media).await;
    let start = std::time::Instant::now();
    hear_each_other(rig).await;
    // A handshake that has to be repeated takes 4 s and more.
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
}

async fn hear_each_other(rig: Rig) {
    let (ann, bob) = rig.two_users().await;
    let (speaker, _keep, mid) = join_voice(&rig, &ann).await;
    let (_listener, mut heard, _) = join_voice(&rig, &bob).await;
    tokio::spawn(async move {
        for i in 0..400 {
            let _ = speaker.send(PeerCommand::Send(
                mid,
                Rtc::Opus,
                EncodedFrame { time: i * 960, data: vec![0xfc, 7, 7].into() },
            ));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    timeout(LIMIT, async {
        while !matches!(heard.recv().await.expect("peer closed"), PeerEvent::Media { video: false, .. }) {}
    })
    .await
    .expect("no voice in time");
}
