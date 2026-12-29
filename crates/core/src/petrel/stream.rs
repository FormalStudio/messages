//! The event stream. It goes on from the last event that was told, so nothing has to be polled for.

use std::sync::{Arc, Weak};
use std::time::Duration;

use futures_util::StreamExt;
use petrel_proto as proto;
use proto::{Event, EventBody, Hello, SendState, Seq};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::AUTHORIZATION;
use tokio_tungstenite::{Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config, tungstenite};

use super::client::Inner;
use super::map::{to_features, to_friends, to_reaction, to_server_info};
use super::{WRONG_SERVER, explain};
use crate::model::{Message, Millis, ServerInfo};
use crate::store::now_ms;
use crate::transport::{ConnectionStatus, StreamPoint, TransportError, TransportEvent, TransportResult};

const OPEN_TIMEOUT: Duration = Duration::from_secs(20);
/// The server pings every 20 s. By the wall clock, so that a machine that slept finds out at once.
const SILENCE_MS: Millis = 45_000;
const LISTEN: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(10);
/// Further behind than this, the list of chats is less to read than what happened.
const BACKLOG: Seq = 5_000;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A stream that said hello, and what to tell before its events.
pub(super) struct Opened {
    pub(super) info: ServerInfo,
    socket: Socket,
    hello: Hello,
    sync: Option<proto::Sync>,
}

/// Why a stream ended.
enum Ended {
    Lost(String),
    /// An event this version cannot read: only the state after it can be had.
    Unreadable(String),
}

const CLOSED: &str = "The server closed the connection";

/// What to show of an error. The certificate is refused with one that only its debug form names.
fn shown(error: &tungstenite::Error) -> String {
    use std::io::ErrorKind::*;
    match error {
        tungstenite::Error::Io(error)
            if matches!(error.kind(), UnexpectedEof | ConnectionReset | ConnectionAborted | BrokenPipe) =>
        {
            CLOSED.into()
        }
        _ if explain(format!("{error:?}")) == WRONG_SERVER => WRONG_SERVER.into(),
        error => error.to_string(),
    }
}

impl Inner {
    pub(super) async fn open(&self) -> TransportResult<Opened> {
        let point = self.reached.lock().clone();
        let ((socket, hello), mut sync) = match point {
            Some(point) => (self.listen(&point).await?, None),
            None => {
                let sync: proto::Sync = self.read(&["sync"], &[]).await?;
                let from = StreamPoint { epoch: sync.epoch.clone(), seq: sync.seq };
                (self.listen(&from).await?, Some(sync))
            }
        };
        // With the stream open: a feature that changes after this is told over it.
        let info = to_server_info(&self.read(&["info"], &[]).await?);
        let behind = self.reached.lock().as_ref().is_some_and(|point| hello.seq - point.seq > BACKLOG);
        if !hello.resumed || behind {
            // Taken with the stream open: whatever comes after it comes over that.
            let fresh: proto::Sync = self.read(&["sync"], &[]).await?;
            if fresh.epoch != hello.epoch {
                return Err(TransportError::Network("the server started a new journal".into()));
            }
            sync = Some(fresh);
        }
        Ok(Opened { info, socket, hello, sync })
    }

    async fn listen(&self, from: &StreamPoint) -> TransportResult<(Socket, Hello)> {
        let failed = |error: String| TransportError::Network(explain(error));
        let mut url = self.server.url(&["stream"], &[("epoch", from.epoch.clone()), ("after", from.seq.to_string())]);
        url.set_scheme("wss").expect("both have a host");
        let mut request = url.as_str().into_client_request().map_err(|error| failed(error.to_string()))?;
        let token = format!("Bearer {}", self.server.token())
            .parse()
            .map_err(|_| failed("the pairing link is damaged".into()))?;
        request.headers_mut().insert(AUTHORIZATION, token);
        let opening = async {
            let (mut socket, _) =
                connect_async_tls_with_config(request, None, true, Some(Connector::Rustls(self.server.tls())))
                    .await
                    .map_err(|error| failed(shown(&error)))?;
            while let Some(frame) = socket.next().await {
                if let Frame::Text(text) = frame.map_err(|error| failed(shown(&error)))? {
                    let hello = serde_json::from_str(&text)
                        .map_err(|error| failed(format!("Unexpected greeting from the server: {error}")))?;
                    return Ok((socket, hello));
                }
            }
            Err(failed(CLOSED.into()))
        };
        tokio::time::timeout(OPEN_TIMEOUT, opening).await.map_err(|_| failed("The server did not answer".into()))?
    }

    fn reach(&self, point: StreamPoint) {
        *self.reached.lock() = Some(point.clone());
        self.emit(TransportEvent::Reached(point));
    }

    async fn message(&self, message: &proto::Message, send: Option<String>, late: Option<Millis>, replayed: bool) {
        let mapped = self.map_message(message).await;
        let stored_at = message.date + late.unwrap_or(0);
        self.emit(TransportEvent::Stored { message: Message { temp_guid: send, ..mapped }, stored_at, replayed });
    }

    async fn tell(self: &Arc<Self>, body: EventBody, replayed: bool) {
        match body {
            EventBody::Message { message, late_ms, send } => self.message(&message, send, late_ms, replayed).await,
            EventBody::MessageChanged { message, reaction } => {
                self.emit(TransportEvent::MessageChanged(self.map_message(&message).await));
                let news = reaction.filter(|change| change.added && !change.reaction.from_me);
                if let Some(news) = news.and_then(|change| to_reaction(&change.reaction, &message, &self.contacts())) {
                    self.emit(TransportEvent::Stored { stored_at: news.date, message: news, replayed });
                }
            }
            EventBody::MessageRemoved { guid } => self.emit(TransportEvent::MessageRemoved { guid }),
            EventBody::Chat { chat } => self.emit(TransportEvent::Chat(self.map_chat(&chat).await)),
            EventBody::ChatRemoved { guid } => self.emit(TransportEvent::ChatRemoved { chat_guid: guid }),
            EventBody::Contacts => {
                let inner = self.clone();
                tokio::spawn(async move {
                    if let Err(error) = inner.refresh_contacts().await {
                        tracing::warn!("contacts: {}", crate::private::scrub(error));
                    }
                });
            }
            EventBody::Scheduled => self.emit(TransportEvent::ScheduledChanged),
            EventBody::Send { send } => {
                if let SendState::Sent { .. } | SendState::Failed { .. } = send.state {
                    self.emit(TransportEvent::Sent { temp_guid: send.id.clone(), outcome: self.outcome(send).await });
                }
            }
            EventBody::Link { link } => self.emit(TransportEvent::AppleLink { up: link.connected.unwrap_or(true) }),
            EventBody::Features { features } => self.emit(TransportEvent::Features(to_features(&features))),
            EventBody::Typing { chat, typing } => self.emit(TransportEvent::Typing { chat_guid: chat, typing }),
            EventBody::Locations { locations } => {
                if let Some(friends) = to_friends(&locations) {
                    self.emit(TransportEvent::Locations(friends));
                }
            }
            EventBody::Unknown => {}
        }
    }
}

/// Tells what comes over `opened` and over every stream after it. Ends with the transport.
pub(super) async fn run(inner: Weak<Inner>, opened: Opened) {
    let mut next = Some(opened);
    let mut wait = RETRY;
    loop {
        if let Some(opened) = next.take() {
            wait = RETRY;
            let ended = follow(&inner, opened).await;
            let Some(inner) = inner.upgrade() else { return };
            let error = match ended {
                Ended::Lost(error) => error,
                Ended::Unreadable(error) => {
                    *inner.reached.lock() = None;
                    error
                }
            };
            tracing::info!("Petrel: the stream ended: {}", crate::private::scrub(&error));
            inner.emit(TransportEvent::Connection { status: ConnectionStatus::Offline, error: Some(error) });
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(RETRY_MAX);
        let Some(inner) = inner.upgrade() else { return };
        match inner.open().await {
            Ok(opened) => next = Some(opened),
            Err(error) => inner
                .emit(TransportEvent::Connection { status: ConnectionStatus::Offline, error: Some(error.to_string()) }),
        }
    }
}

async fn follow(inner: &Weak<Inner>, opened: Opened) -> Ended {
    let gone = || Ended::Lost("the transport is gone".into());
    let Opened { info, mut socket, hello, sync } = opened;
    let mut told = {
        let Some(inner) = inner.upgrade() else { return gone() };
        inner.emit(TransportEvent::Server(info));
        if let Some(sync) = &sync {
            inner.emit(TransportEvent::Synced { chats: inner.map_chats(&sync.chats).await });
            inner.reach(StreamPoint { epoch: hello.epoch.clone(), seq: sync.seq });
        }
        inner.emit(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
        inner.emit(TransportEvent::AppleLink { up: hello.link.connected.unwrap_or(true) });
        inner.reached.lock().as_ref().map_or(hello.seq, |point| point.seq)
    };
    let mut caught_up = false;
    let mut heard = now_ms();
    let mut tick = tokio::time::interval(LISTEN);
    loop {
        if !caught_up && told >= hello.seq {
            caught_up = true;
            let Some(inner) = inner.upgrade() else { return gone() };
            inner.emit(TransportEvent::CaughtUp);
        }
        let frame = tokio::select! {
            frame = socket.next() => frame,
            _ = tick.tick() => {
                if now_ms() - heard > SILENCE_MS {
                    return Ended::Lost("The server fell silent".into());
                }
                continue;
            }
        };
        heard = now_ms();
        let text = match frame {
            Some(Ok(Frame::Text(text))) => text,
            Some(Ok(Frame::Close(_))) | None => return Ended::Lost(CLOSED.into()),
            Some(Ok(_)) => continue,
            Some(Err(error)) => return Ended::Lost(shown(&error)),
        };
        let event: Event = match serde_json::from_str(&text) {
            Ok(event) => event,
            Err(error) => return Ended::Unreadable(format!("Unexpected event from the server: {error}")),
        };
        // The list of chats was read after these happened.
        if event.seq.is_some_and(|seq| seq <= told) {
            continue;
        }
        let Some(inner) = inner.upgrade() else { return gone() };
        inner.tell(event.body, event.seq.is_some_and(|seq| seq <= hello.seq)).await;
        if let Some(seq) = event.seq {
            told = seq;
            inner.reach(StreamPoint { epoch: hello.epoch.clone(), seq });
        }
    }
}
