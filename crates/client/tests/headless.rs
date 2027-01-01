//! A client without a window against a real server. Stays out of rooms, as there the sound
//! devices are opened.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sleep_client::backend::{Credentials, HistoryRequest};
use sleep_client::settings::Settings;
use sleep_client::{Client, Command, Fixed, Model, Storage, Update};
use sleep_protocol::{ChannelKind, MessageBody};
use sleep_server::{Config, Media, Server};
use tokio::sync::mpsc::UnboundedReceiver;

#[derive(Clone, Default)]
struct Kept(Arc<Mutex<Option<String>>>);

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

    fn save_settings(&self, _settings: &Settings) {}

    fn plugin_files(&self, folder: &str) -> anyhow::Result<PathBuf> {
        Ok(folder.into())
    }
}

struct Bot {
    client: Client,
    updates: UnboundedReceiver<Update>,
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
    first.client.send(Command::SignIn(Credentials {
        server: address.clone(),
        username: "ann".into(),
        password: "password-1".into(),
        register: Some(String::new()),
    }));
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
    second.client.send(Command::SendMessage(topic, MessageBody { content: "hello".into() }));
    first.until(|m, _| m.messages(topic).iter().any(|m| m.content == "hello")).await;

    first.client.send(Command::SetMuted { muted: true, deafened: false });
    first.until(|m, _| m.muted).await;
    first.client.send(Command::SignOut);
    first.until(|_, u| matches!(u, Update::SignedOut(None))).await;
    assert!(first.client.model.me.is_none() && first.client.model.muted && kept.token("").is_none());
}
