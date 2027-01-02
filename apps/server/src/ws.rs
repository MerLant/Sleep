use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use futures_util::{SinkExt, StreamExt};
use sleep_protocol::*;
use tokio::time::{Instant, interval, timeout};
use tracing::debug;

use crate::Shared;
use crate::api::Auth;
use crate::hub::ConnId;

const PING_EVERY: Duration = Duration::from_secs(20);
const DEAD_AFTER: Duration = Duration::from_secs(50);
const WRITE_LIMIT: Duration = Duration::from_secs(10);
/// SDP is the largest thing a client sends.
const MAX_COMMAND: usize = 128 * 1024;

pub async fn upgrade(State(app): State<Shared>, auth: Auth, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(MAX_COMMAND).on_upgrade(move |socket| async move {
        // Register before taking the snapshot: changes made in between are
        // queued and re-applied after it, so none are lost.
        let (conn, inbox) = app.hub.connect(auth.user.id, auth.token);
        if let Err(e) = serve(&app, socket, conn, auth.user.id, inbox).await {
            debug!("connection {conn}: {e}");
        }
        app.hub.disconnect(conn, auth.user.id);
    })
}

async fn serve(
    app: &Shared,
    socket: WebSocket,
    conn: ConnId,
    me: UserId,
    mut inbox: tokio::sync::mpsc::Receiver<axum::extract::ws::Utf8Bytes>,
) -> anyhow::Result<()> {
    let (mut sink, mut stream) = socket.split();
    let ready = ServerEvent::Ready {
        protocol: PROTOCOL_VERSION,
        me,
        users: app.storage.users().await?,
        channels: app.storage.channels().await?,
        online: app.hub.online(),
        voice: app.hub.voice_states(),
    };
    sink.send(Message::Text(serde_json::to_string(&ready)?.into())).await?;

    let mut ping = interval(PING_EVERY);
    let mut last_seen = Instant::now();
    loop {
        tokio::select! {
            out = inbox.recv() => match out {
                Some(text) => timeout(WRITE_LIMIT, sink.send(Message::Text(text))).await??,
                // The hub dropped us: logged out or too slow.
                None => {
                    let _ = timeout(WRITE_LIMIT, sink.close()).await;
                    return Ok(());
                }
            },
            message = stream.next() => {
                last_seen = Instant::now();
                match message {
                    None | Some(Ok(Message::Close(_))) => return Ok(()),
                    Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                        Ok(command) => handle(app, conn, me, command).await,
                        Err(e) => app.hub.send(
                            conn,
                            &ServerEvent::Error { message: format!("bad command: {e}"), code: Some(ErrorCode::BadCommand) },
                        ),
                    },
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Err(e.into()),
                }
            },
            _ = ping.tick() => {
                if last_seen.elapsed() > DEAD_AFTER {
                    anyhow::bail!("no heartbeat");
                }
                timeout(WRITE_LIMIT, sink.send(Message::Ping(Default::default()))).await??;
            }
        }
    }
}

async fn handle(app: &Shared, conn: ConnId, me: UserId, command: ClientCommand) {
    let hub = &app.hub;
    match command {
        ClientCommand::Typing { channel_id } => {
            hub.broadcast(&ServerEvent::Typing { channel_id, user_id: me });
        }
        ClientCommand::VoiceJoin { channel_id, offer, tracks } => match app.storage.channel(channel_id).await {
            Ok(c) if c.kind == ChannelKind::Voice => hub.join_voice(conn, me, channel_id, offer, tracks).await,
            _ => hub.send(
                conn,
                &ServerEvent::Error {
                    message: "no such voice channel".into(),
                    code: Some(ErrorCode::NoVoiceChannel),
                },
            ),
        },
        ClientCommand::VoiceAnswer { session, answer } => hub.voice_answer(me, session, answer),
        ClientCommand::VoiceUpdate { muted, deafened } => hub.update_voice(conn, me, muted, deafened),
        ClientCommand::VoicePublish { tracks } => hub.publish(conn, me, tracks),
        ClientCommand::VoiceSubscribe { tracks } => hub.subscribe(conn, me, tracks),
        ClientCommand::VoiceLeave => hub.leave_voice_on(conn, me),
    }
}
