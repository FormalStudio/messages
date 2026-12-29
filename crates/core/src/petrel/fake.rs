//! A small Petrel on localhost for tests: the real protocol, over TLS with a certificate of its own.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use petrel_proto::*;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

pub const TOKEN: &str = "a-token-for-tests";

/// What the server knows, for a test to set up and look at.
pub struct World {
    pub info: Info,
    pub chats: Vec<Chat>,
    pub messages: Vec<Message>,
    pub contacts: Vec<Contact>,
    pub scheduled: Vec<Scheduled>,
    pub sends: HashMap<String, Send>,
    pub uploads: HashMap<String, Vec<u8>>,
    pub files: HashMap<String, Vec<u8>>,
    pub locations: Locations,
    pub journal: Vec<Event>,
    /// The journal no longer has what came before this.
    pub oldest: Seq,
    /// The next sends are taken, and the connection ends without an answer.
    pub answers_lost: usize,
    /// The next sends never get here.
    pub sends_lost: usize,
    /// What the next send is refused with.
    pub refuse: Option<(u16, ErrorCode, &'static str)>,
    /// Sends are taken, and stay on their way.
    pub slow: bool,
    /// Takes no connection.
    pub down: bool,
    /// What every request of this path is answered with instead.
    pub redirect: Option<String>,
    pub requests: Vec<Request>,
    streams: Vec<mpsc::UnboundedSender<Option<String>>>,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: Vec<String>,
    pub query: HashMap<String, String>,
    pub token: String,
    pub known: String,
    pub body: Vec<u8>,
}

impl Request {
    /// `GET chats/a/messages`.
    pub fn line(&self) -> String {
        format!("{} {}", self.method, self.path.join("/"))
    }
}

pub struct Petrel {
    pub link: String,
    pub world: Arc<Mutex<World>>,
}

/// Any feature the protocol knows, so the client shows all it can.
pub fn features(available: bool, reason: Option<&str>) -> Vec<FeatureState> {
    use Feature::*;
    [
        SendText,
        SendFile,
        NewChat,
        Schedule,
        React,
        ReactEmoji,
        Reply,
        Edit,
        Unsend,
        MarkRead,
        MarkUnread,
        Typing,
        Notify,
        GroupName,
        GroupMembers,
        LeaveGroup,
        DeleteChat,
        FindMy,
    ]
    .map(|feature| FeatureState { feature, available, reason: reason.map(str::to_owned) })
    .to_vec()
}

pub fn chat(guid: &str) -> Chat {
    Chat {
        guid: guid.into(),
        identifier: guid.into(),
        group_id: None,
        service: Service::IMessage,
        is_group: false,
        name: None,
        members: vec![guid.into()],
        archived: false,
        pinned: false,
        muted: false,
        photo: None,
        unread: 0,
        last_message: None,
    }
}

pub fn text(index: u32, text: &str) -> Part {
    Part::Text { index, runs: vec![Run { text: text.into(), ..Run::default() }] }
}

pub fn message(guid: &str, chat: &str, words: &str, date: Millis) -> Message {
    Message {
        guid: guid.into(),
        chat: chat.into(),
        from: Some(chat.into()),
        date,
        parts: vec![text(0, words)],
        ..Message::default()
    }
}

impl World {
    /// Puts a message in the table, at the row after the last one.
    pub fn store(&mut self, message: Message) -> Message {
        self.info.row += 1;
        let message = Message { row: self.info.row, ..message };
        self.messages.push(message.clone());
        message
    }

    fn chat(&self, guid: &str) -> Option<Chat> {
        let chat = self.chats.iter().find(|chat| chat.guid == guid)?;
        let last = self.messages.iter().filter(|message| message.chat == guid).max_by_key(|message| message.position());
        Some(Chat { last_message: last.cloned().map(Box::new).or(chat.last_message.clone()), ..chat.clone() })
    }

    /// Writes an event down and tells whoever is connected.
    pub fn tell(&mut self, body: EventBody) {
        self.info.seq += 1;
        let event = Event { seq: Some(self.info.seq), body };
        self.journal.push(event.clone());
        self.say(&event);
    }

    /// Tells it without a number.
    pub fn say(&mut self, event: &Event) {
        self.say_raw(&serde_json::to_string(event).unwrap());
    }

    pub fn say_raw(&mut self, text: &str) {
        self.streams.retain(|stream| stream.send(Some(text.to_owned())).is_ok());
    }

    /// A message that reaches the Mac now, with the date it has.
    pub fn arrives(&mut self, message: Message, late_ms: Option<Millis>) -> Message {
        let message = self.store(message);
        self.tell(EventBody::Message { message: Box::new(message.clone()), late_ms, send: None });
        message
    }

    pub fn hang_up(&mut self) {
        self.streams.drain(..).for_each(|stream| drop(stream.send(None)));
    }

    /// How often `line` was asked for.
    pub fn count(&self, line: &str) -> usize {
        self.requests.iter().filter(|request| request.line() == line).count()
    }

    fn accept(
        &mut self,
        id: &str,
        chat: &str,
        words: Option<String>,
        upload: Option<(String, String)>,
        now: Millis,
    ) -> Send {
        if let Some(known) = self.sends.get(id) {
            return known.clone();
        }
        let state = if self.slow {
            SendState::Handed
        } else {
            SendState::Sent { message: Box::new(self.sent(id, chat, words, upload, now)) }
        };
        let send = Send { id: id.into(), chat: Some(chat.into()), state };
        self.sends.insert(id.into(), send.clone());
        send
    }

    fn sent(
        &mut self,
        id: &str,
        chat: &str,
        words: Option<String>,
        upload: Option<(String, String)>,
        now: Millis,
    ) -> Message {
        let part = match upload {
            Some((id, name)) => {
                let bytes = self.uploads[&id].len() as u64;
                Part::Attachment {
                    index: 0,
                    attachment: Attachment {
                        guid: format!("file-{id}"),
                        name,
                        mime: "image/png".into(),
                        bytes,
                        ready: true,
                        ..Attachment::default()
                    },
                }
            }
            None => text(0, &words.unwrap_or_default()),
        };
        self.store(Message {
            guid: format!("sent-{id}"),
            chat: chat.into(),
            from_me: true,
            date: now,
            parts: vec![part],
            ..Message::default()
        })
    }
}

struct Shown(Arc<CertifiedKey>);

impl std::fmt::Debug for Shown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shown")
    }
}

impl ResolvesServerCert for Shown {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.0.clone())
    }
}

fn certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let made = rcgen::generate_simple_self_signed(vec!["petrel".into()]).unwrap();
    (made.cert.der().clone(), PrivateKeyDer::try_from(made.signing_key.serialize_der()).unwrap())
}

impl Petrel {
    pub async fn start() -> Self {
        let (certificate, key) = certificate();
        Self::show(certificate, key).await
    }

    /// Shows a certificate that belongs to another key.
    pub async fn with_stolen_certificate() -> Self {
        Self::show(certificate().0, certificate().1).await
    }

    async fn show(certificate: CertificateDer<'static>, key: PrivateKeyDer<'static>) -> Self {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key = provider.key_provider.load_private_key(key).unwrap();
        let fingerprint = Sha256::digest(&certificate).into();
        let shown = Shown(Arc::new(CertifiedKey::new(vec![certificate], key)));
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap();
        let config = config.with_no_client_auth().with_cert_resolver(Arc::new(shown));
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let world = Arc::new(Mutex::new(World {
            info: Info {
                version: "0.1.0".into(),
                macos: "27.3".into(),
                account: Some("me@example.com".into()),
                epoch: "first".into(),
                seq: 0,
                row: 0,
                link: Link { connected: Some(true), since: None, protected: true },
                features: features(true, None),
            },
            chats: Vec::new(),
            messages: Vec::new(),
            contacts: Vec::new(),
            scheduled: Vec::new(),
            sends: HashMap::new(),
            uploads: HashMap::new(),
            files: HashMap::new(),
            locations: Locations::default(),
            journal: Vec::new(),
            oldest: 0,
            answers_lost: 0,
            sends_lost: 0,
            refuse: None,
            slow: false,
            down: false,
            redirect: None,
            requests: Vec::new(),
            streams: Vec::new(),
        }));
        let shared = world.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let (acceptor, world) = (acceptor.clone(), shared.clone());
                tokio::spawn(async move {
                    if world.lock().down {
                        return;
                    }
                    if let Ok(stream) = acceptor.accept(tcp).await {
                        serve(stream, world).await;
                    }
                });
            }
        });
        Self { link: Pairing { address, token: TOKEN.into(), fingerprint }.to_string(), world }
    }

    /// The link with another certificate in it.
    pub fn wrong_link(&self) -> String {
        Pairing { fingerprint: [7; 32], ..self.link.parse().unwrap() }.to_string()
    }
}

type Tls = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;

enum Answer {
    Json(u16, Value),
    Bytes(Vec<u8>),
    Elsewhere(String),
    Unchanged,
    HangUp,
}

fn refused(status: u16, code: ErrorCode, message: &str) -> Answer {
    Answer::Json(status, json!(Failure { error: ErrorInfo { code, message: message.into() } }))
}

fn found<T: serde::Serialize>(what: Option<T>) -> Answer {
    what.map_or_else(
        || refused(404, ErrorCode::NotFound, "there is no such thing"),
        |what| Answer::Json(200, json!(what)),
    )
}

async fn serve(mut stream: Tls, world: Arc<Mutex<World>>) {
    let mut buffer = Vec::new();
    loop {
        let end = loop {
            if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
            if !matches!(stream.read_buf(&mut buffer).await, Ok(read) if read > 0) {
                return;
            }
        };
        let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
        let header = |name: &str| {
            head.lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.trim().to_owned())
        };
        let length: usize = header("content-length").and_then(|length| length.parse().ok()).unwrap_or(0);
        while buffer.len() < end + length {
            if !matches!(stream.read_buf(&mut buffer).await, Ok(read) if read > 0) {
                return;
            }
        }
        let mut line = head.split_whitespace();
        let (method, target) = (line.next().unwrap_or_default().to_owned(), line.next().unwrap_or("/"));
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let decode = |text: &str| percent_encoding::percent_decode_str(text).decode_utf8_lossy().into_owned();
        let request = Request {
            method,
            path: path.trim_start_matches("/v1/").split('/').map(decode).collect(),
            query: query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .map(|(key, value)| (key.to_owned(), decode(&value.replace('+', " "))))
                .collect(),
            token: header("authorization").unwrap_or_default(),
            known: header("if-none-match").unwrap_or_default(),
            body: buffer[end..end + length].to_vec(),
        };
        buffer.drain(..end + length);
        world.lock().requests.push(request.clone());
        if let Some(key) = header("sec-websocket-key") {
            return follow(stream, world, &request, &key).await;
        }
        let (status, kind, extra, body) = match answer(&mut world.lock(), &request) {
            Answer::Json(status, body) => {
                (status, "application/json", "ETag: \"1\"\r\n".to_owned(), body.to_string().into_bytes())
            }
            Answer::Bytes(bytes) => (200, "application/octet-stream", String::new(), bytes),
            Answer::Elsewhere(to) => (307, "text/plain", format!("Location: {to}\r\n"), Vec::new()),
            Answer::Unchanged => (304, "text/plain", String::new(), Vec::new()),
            Answer::HangUp => return,
        };
        let date = chrono::Utc::now().format("%a, %d %b %Y %H:%M:%S GMT");
        let head = format!(
            "HTTP/1.1 {status} X\r\nDate: {date}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{extra}\r\n",
            body.len()
        );
        if stream.write_all(&[head.as_bytes(), &body].concat()).await.is_err() || stream.flush().await.is_err() {
            return;
        }
    }
}

fn answer(world: &mut World, request: &Request) -> Answer {
    if let Some(to) = &world.redirect {
        return Answer::Elsewhere(to.clone());
    }
    if request.token != format!("Bearer {TOKEN}") {
        return refused(401, ErrorCode::Unauthorized, "the token is missing or wrong");
    }
    let now = chrono::Utc::now().timestamp_millis();
    let path: Vec<&str> = request.path.iter().map(String::as_str).collect();
    let limit = request.query.get("limit").and_then(|limit| limit.parse().ok()).unwrap_or(50);
    let page = |mut messages: Vec<Message>| {
        let more = messages.len() > limit;
        messages.truncate(limit);
        Answer::Json(200, json!(Page { messages, more }))
    };
    let list = |name: &str| {
        request.query.get(name).map(|list| list.split(',').map(str::to_owned).collect::<HashSet<String>>())
    };
    match (request.method.as_str(), path.as_slice()) {
        ("GET", ["info"]) => Answer::Json(200, json!(world.info)),
        ("GET", ["sync"]) => {
            let chats = world.chats.iter().filter_map(|chat| world.chat(&chat.guid)).collect();
            Answer::Json(200, json!(Sync { epoch: world.info.epoch.clone(), seq: world.info.seq, chats }))
        }
        ("GET", ["chats", guid]) => found(world.chat(guid)),
        ("GET", ["chats", guid, "messages"]) => {
            let before = request.query.get("before").map(|before| before.parse::<Position>().unwrap());
            let mut messages: Vec<Message> = world
                .messages
                .iter()
                .filter(|message| message.chat == *guid && before.is_none_or(|before| message.position() < before))
                .cloned()
                .collect();
            messages.sort_by_key(|message| std::cmp::Reverse(message.position()));
            page(messages)
        }
        ("GET", ["messages"]) => match (list("guids"), request.query.get("after_row")) {
            (Some(guids), None) => Answer::Json(
                200,
                json!(world.messages.iter().filter(|message| guids.contains(&message.guid)).collect::<Vec<_>>()),
            ),
            (None, Some(row)) => {
                let row: i64 = row.parse().unwrap();
                page(world.messages.iter().filter(|message| message.row > row).cloned().collect())
            }
            _ => refused(400, ErrorCode::Invalid, "either guids or after_row"),
        },
        ("GET", ["search"]) => {
            let (words, chats, from) =
                (request.query.get("q").cloned().unwrap_or_default().to_lowercase(), list("chat"), list("from"));
            let number = |name: &str| request.query.get(name).and_then(|value| value.parse::<Millis>().ok());
            let before = request.query.get("before").map(|before| before.parse::<Position>().unwrap());
            let (since, until) = (number("since").unwrap_or(Millis::MIN), number("until").unwrap_or(Millis::MAX));
            let mut messages: Vec<Message> = world
                .messages
                .iter()
                .filter(|message| message.text().to_lowercase().contains(&words))
                .filter(|message| chats.as_ref().is_none_or(|chats| chats.contains(&message.chat)))
                .filter(|message| {
                    from.as_ref().is_none_or(|from| from.contains(message.from.as_deref().unwrap_or("me")))
                })
                .filter(|message| message.date > since && message.date <= until && message.event.is_none())
                .filter(|message| before.is_none_or(|before| message.position() < before))
                .cloned()
                .collect();
            messages.sort_by_key(|message| std::cmp::Reverse(message.position()));
            page(messages)
        }
        ("GET", ["messages", guid]) => found(world.messages.iter().find(|message| message.guid == *guid)),
        ("GET", ["locations"]) => Answer::Json(200, json!(world.locations)),
        ("GET", ["map"]) => Answer::Bytes(b"\x89PNG map".to_vec()),
        ("GET", ["contacts"]) if request.known == "\"1\"" => Answer::Unchanged,
        ("GET", ["contacts"]) => Answer::Json(200, json!(world.contacts)),
        ("GET", ["contacts", id, "photo"]) => {
            world.files.get(*id).cloned().map_or_else(|| found(None::<()>), Answer::Bytes)
        }
        ("GET", ["attachments", guid]) => {
            world.files.get(*guid).cloned().map_or_else(|| found(None::<()>), Answer::Bytes)
        }
        ("GET", ["scheduled"]) => Answer::Json(200, json!(world.scheduled)),
        ("GET", ["sends", id]) => found(world.sends.get(*id)),
        ("DELETE", ["sends", id]) => {
            let never = SendState::Failed { reached: Reached::No, reason: "It never reached the Mac".into() };
            let send = world.sends.entry((*id).to_owned()).or_insert_with(|| Send {
                id: (*id).to_owned(),
                chat: None,
                state: never,
            });
            Answer::Json(200, json!(send))
        }
        ("PUT", ["uploads", id]) => {
            world.uploads.insert((*id).to_owned(), request.body.clone());
            Answer::Json(204, Value::Null)
        }
        ("POST", ["chats", guid, "messages"]) => {
            let new: NewMessage = serde_json::from_slice(&request.body).unwrap();
            let upload = new.upload.map(|upload| (upload, new.name.unwrap_or_default()));
            let usable = |name: &str| {
                (1..=200).contains(&name.len())
                    && !name.starts_with('.')
                    && !name.contains(['/', '\\', ':'])
                    && !name.contains(char::is_control)
            };
            if upload.as_ref().is_some_and(|(_, name)| !usable(name)) {
                return refused(400, ErrorCode::Invalid, "the file has no name that can be used");
            }
            send(world, &new.id, guid, new.text, upload, now)
        }
        ("POST", ["chats"]) => {
            let new: NewChat = serde_json::from_slice(&request.body).unwrap();
            let guid = new.addresses.join("+");
            if world.chat(&guid).is_none() {
                world.chats.push(Chat {
                    members: new.addresses.clone(),
                    is_group: new.addresses.len() > 1,
                    ..chat(&guid)
                });
            }
            send(world, &new.id, &guid, Some(new.text), None, now)
        }
        ("POST", ["scheduled"]) => {
            let entry: Scheduled = serde_json::from_slice(&request.body).unwrap();
            world.scheduled.push(entry.clone());
            Answer::Json(200, json!(entry))
        }
        ("DELETE", ["scheduled", id]) => {
            world.scheduled.retain(|entry| entry.id != *id);
            Answer::Json(204, Value::Null)
        }
        ("POST", ["messages", guid, action]) => {
            if let Some((status, code, why)) = world.refuse.take() {
                return refused(status, code, why);
            }
            let Some(message) = world.messages.iter_mut().find(|message| message.guid == *guid) else {
                return found(None::<()>);
            };
            match *action {
                "edit" => {
                    let edit: Edit = serde_json::from_slice(&request.body).unwrap();
                    message.edited_at = Some(now);
                    message
                        .parts
                        .iter_mut()
                        .filter(|part| matches!(part, Part::Text { index, .. } if *index == edit.part))
                        .for_each(|part| *part = text(edit.part, &edit.text));
                }
                "unsend" => {
                    let unsend: Unsend = serde_json::from_slice(&request.body).unwrap();
                    let here = |part: &Part| matches!(part, Part::Text { index, .. } | Part::Attachment { index, .. } if *index == unsend.part);
                    message
                        .parts
                        .iter_mut()
                        .filter(|part| here(part))
                        .for_each(|part| *part = Part::Unsent { index: unsend.part });
                }
                _ => {}
            }
            Answer::Json(200, json!(message))
        }
        ("POST", ["chats", guid, "read"]) => found(world.chat(guid)),
        _ => Answer::Json(204, Value::Null),
    }
}

fn send(
    world: &mut World,
    id: &str,
    chat: &str,
    words: Option<String>,
    upload: Option<(String, String)>,
    now: Millis,
) -> Answer {
    if let Some((status, code, why)) = world.refuse.take() {
        return refused(status, code, why);
    }
    if world.sends_lost > 0 {
        world.sends_lost -= 1;
        return Answer::HangUp;
    }
    let send = world.accept(id, chat, words, upload, now);
    if world.answers_lost > 0 {
        world.answers_lost -= 1;
        return Answer::HangUp;
    }
    Answer::Json(if world.slow { 202 } else { 200 }, json!(send))
}

async fn follow(mut stream: Tls, world: Arc<Mutex<World>>, request: &Request, key: &str) {
    if request.token != format!("Bearer {TOKEN}") {
        let _ = stream.write_all(b"HTTP/1.1 401 X\r\nContent-Length: 0\r\n\r\n").await;
        return;
    }
    let accept = derive_accept_key(key.as_bytes());
    let head = format!(
        "HTTP/1.1 101 X\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    if stream.write_all(head.as_bytes()).await.is_err() || stream.flush().await.is_err() {
        return;
    }
    let mut socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
    let (sender, mut live) = mpsc::unbounded_channel();
    let missed: Vec<String> = {
        let mut world = world.lock();
        let after: Seq = request.query.get("after").and_then(|after| after.parse().ok()).unwrap_or(-1);
        let resumed =
            request.query.get("epoch") == Some(&world.info.epoch) && after >= world.oldest && after <= world.info.seq;
        let hello =
            Hello { epoch: world.info.epoch.clone(), seq: world.info.seq, resumed, link: world.info.link.clone() };
        let events = world
            .journal
            .iter()
            .filter(|event| resumed && event.seq > Some(after))
            .map(|event| serde_json::to_string(event).unwrap());
        let missed = std::iter::once(serde_json::to_string(&hello).unwrap()).chain(events).collect();
        world.streams.push(sender);
        missed
    };
    for text in missed {
        if socket.send(Frame::text(text)).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            text = live.recv() => match text.flatten() {
                Some(text) => if socket.send(Frame::text(text)).await.is_err() { return },
                None => return,
            },
            frame = socket.next() => if !matches!(frame, Some(Ok(_))) { return },
        }
    }
}
