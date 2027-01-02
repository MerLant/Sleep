//! A client without a window against a real server. Stays out of rooms, as there the sound
//! devices are opened.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sleep_client::backend::{Credentials, HistoryRequest};
use sleep_client::settings::Settings;
use sleep_client::{Client, Command, Fixed, Incoming, Model, Storage, Update};
const ROOM: &str = "out";
const VOICE: &str = "voice";
use sleep_protocol::{AuthResponse, ChannelKind, MAX_MESSAGE_CHARS, Role, ServerEvent, User, UserId};
use sleep_server::{Config, Media, Server};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Clone, Default)]
struct Kept(Arc<Mutex<Option<String>>>, Arc<Mutex<Option<Settings>>>);

impl Storage for Kept {
    fn token(&self, _server: &str) -> Option<String> {
        self.0.lock().unwrap().clone()
    }

    fn save_token(&self, _server: &str, token: &str) {
        *self.0.lock().unwrap() = Some(token.into());
    }

    fn forget_token(&self, _server: &str) {
        *self.0.lock().unwrap() = None;
    }

    fn save_settings(&self, settings: &Settings) {
        *self.1.lock().unwrap() = Some(settings.clone());
    }

    fn plugin_files(&self, folder: &str) -> anyhow::Result<PathBuf> {
        Ok(folder.into())
    }
}

struct Bot {
    client: Client,
    updates: UnboundedReceiver<Incoming>,
}

impl Bot {
    fn start(server: &str, storage: impl Storage) -> Self {
        let settings = Settings { server: server.into(), ..Settings::default() };
        let (client, updates) = Client::start(settings, storage).unwrap();
        Self { client, updates }
    }

    async fn until(&mut self, done: impl Fn(&Model, &Update) -> bool) {
        let wait = async {
            loop {
                let update = self.client.next(&mut self.updates).await.expect("the backend is gone");
                if done(&self.client.model, &update) {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait).await.expect("no such update in time");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn signs_in_and_talks_without_a_window() {
    let dir = tempfile::tempdir().unwrap();
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let media = Media { listen: any, public_ips: vec![], turn: None };
    let config = Config { listen: any, database: dir.path().join("t.db"), media, ..Config::default() };
    let server = Server::start(config).await.unwrap();
    let address = format!("http://{}", server.addr);

    let kept = Kept::default();
    let mut first = Bot::start(&address, kept.clone());
    first.until(|_, u| matches!(u, Update::SignedOut(None))).await;
    first.client.sign_in(Credentials {
        server: address.clone(),
        username: "ann".into(),
        password: "password-1".into(),
        register: Some(String::new()),
    });
    assert_eq!(kept.1.lock().unwrap().as_ref().unwrap().username, "ann");
    first.until(|m, _| m.me.is_some()).await;
    assert!(first.client.model.reachable);

    // Another one, with nothing but the token.
    let mut second = Bot::start(&address, Fixed { token: kept.token("").unwrap(), files: dir.path().into() });
    second.until(|m, _| m.me.is_some()).await;
    assert_eq!(second.client.model.me, first.client.model.me);

    let topic = first.client.model.channels.iter().find(|c| c.kind == ChannelKind::Text).unwrap().id;
    let (id, before) = first.client.model.histories.entry(topic).or_default().request(false).unwrap();
    first.client.send(Command::LoadHistory(HistoryRequest { id, channel: topic, before }));
    first.until(|m, _| m.histories[&topic].loaded()).await;
    assert!(second.client.send_message(topic, " \n").is_err());
    assert!(second.client.send_message(topic, &"я".repeat(MAX_MESSAGE_CHARS + 1)).is_err());
    second.client.send_message(topic, " hello ").unwrap();
    first.until(|m, _| m.messages(topic).iter().any(|m| m.content == "hello")).await;

    // Every key is a reason to call this, but the others hear of it once.
    let room = first.client.model.channels.iter().find(|c| c.kind == ChannelKind::Voice).unwrap().id;
    for channel in [topic, topic, topic, room] {
        second.client.typing(channel);
    }
    let heard = std::cell::RefCell::new(vec![]);
    first
        .until(|_, u| {
            if let Update::Server(ServerEvent::Typing { channel_id, .. }) = u {
                heard.borrow_mut().push(*channel_id);
            }
            heard.borrow().last() == Some(&room)
        })
        .await;
    assert_eq!(heard.take(), [topic, room]);

    first.client.send(Command::SetMuted { muted: true, deafened: false });
    first.until(|m, _| m.muted).await;
    first.client.send(Command::SignOut);
    first.until(|_, u| matches!(u, Update::SignedOut(None))).await;
    assert!(first.client.model.me.is_none() && first.client.model.muted && kept.token("").is_none());
}

/// The user changes their mind while the server is slow.
#[tokio::test]
async fn an_answer_that_comes_after_signing_out_is_ignored() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    let kept = Kept::default();
    let mut bot = Bot::start("", kept.clone());
    bot.until(|_, u| matches!(u, Update::SignedOut(None))).await;
    let (username, password) = ("ann".into(), "password-1".into());
    bot.client.sign_in(Credentials { server, username, password, register: None });
    let (mut stream, _) = listener.accept().await.unwrap();
    bot.client.send(Command::SignOut);
    bot.until(|_, u| matches!(u, Update::SignedOut(None))).await;

    let user = User { id: UserId(1), username: "ann".into(), display_name: "Ann".into(), role: Role::Member };
    let body = serde_json::to_string(&AuthResponse { token: "token".into(), user }).unwrap();
    let head = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}", body.len());
    stream.write_all(format!("{head}\r\n\r\n{body}").as_bytes()).await.unwrap();
    let late = tokio::time::timeout(Duration::from_millis(500), bot.client.next(&mut bot.updates)).await;
    assert!(late.is_err() && bot.client.model.me.is_none());
    assert_eq!(kept.token(""), None, "the next start would sign in by itself");
}

#[tokio::test]
async fn settings_are_stored_by_whatever_changes_them() {
    let kept = Kept::default();
    sleep_plugin_host::loader::add("channel", sleep_plugin_channel::SLEEP_PLUGIN.exports);
    let initial = Settings { plugins: vec!["channel".into()], ..Settings::default() };
    let (mut client, mut updates) = Client::start(initial, kept.clone()).unwrap();
    let stored = || kept.1.lock().unwrap().take();
    let user = UserId(1);
    let volume = |s: &Settings| s.volume(user, "");

    while client.settings().running().exits().next().is_none() {
        let event = tokio::time::timeout(Duration::from_secs(5), updates.recv()).await.unwrap().unwrap();
        client.update(event);
    }
    client.set_value(ROOM, VOICE, 0.0);
    assert!(stored().is_some_and(|s| s.sound.slot(ROOM).unwrap().values[VOICE] == 0.0));
    client.set_value(ROOM, VOICE, 0.0);
    assert!(stored().is_none());

    // A slider tells of every move of the mouse, also of those that change nothing.
    client.set_volume(user, "", 50);
    assert!(stored().is_some_and(|s| volume(&s) == 50));
    client.set_volume(user, "", 50);
    assert!(stored().is_none() && volume(client.settings()) == 50);

    client.switch_off("channel");
    let disabled = stored().unwrap();
    assert!(disabled.plugins.is_empty() && disabled.running().exits().next().is_none());
    assert_eq!(disabled.sound.slot(ROOM).unwrap().values[VOICE], 0.);
    for _ in 0..2 {
        client.switch_on_after_restart("new");
        assert_eq!(client.settings().plugins, ["new"]);
    }
    assert!(stored().is_some_and(|s| s.plugins == ["new"]));
    client.switch_off("new");
    assert!(stored().is_some_and(|s| s.plugins.is_empty()));
}
