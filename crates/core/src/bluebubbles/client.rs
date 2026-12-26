use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use base64::Engine as _;
use futures_util::StreamExt;
use futures_util::future::join_all;
use parking_lot::{Mutex, RwLock};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Map, Value, json};
use tokio::sync::{Semaphore, mpsc};
use url::Url;

use super::map::{
    MapOptions, RawAttachment, RawChat, RawContact, RawHandle, RawMessage, RawServerInfo, repair_lone_surrogates,
    to_chat, to_contact, to_handle, to_message, to_server_info,
};
use super::socket::{SocketEvent, SocketIo};
use crate::attachments::{
    AttachmentCache, AttachmentSource, TRANSFER_TIMEOUT, avatars_beside, download_plan, file_of, path_string,
    stream_to, write_square,
};
use crate::contacts::ContactIndex;
use crate::dedupe::sha1_hex;
use crate::model::{
    Chat, Contact, FocusStatus, Message, Millis, ScheduledMessage, ServerInfo, Service, TapbackKind, macos_major,
};
use crate::private::scrub;
use crate::transport::*;

#[derive(Clone, Debug)]
pub struct BlueBubblesOptions {
    pub url: String,
    pub password: String,
    pub attachments_dir: PathBuf,
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The server waits half a minute for the chat to leave chat.db.
const DELETE_TIMEOUT: Duration = Duration::from_secs(45);
/// A Mac that went to sleep takes no connection. Giving up on that is an answer: nothing left.
const SEND_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const ICON_TIMEOUT: Duration = Duration::from_secs(3);
const ICON_SLOTS: usize = 6;
const ICONS_DOUBTED: &str = "chat-icons-doubted";
/// Every contact photo is a full RGBA bitmap while it is cut square.
const CONTACT_AVATARS: usize = 4;

/// What a message query has to join for a message to map completely.
const FULL_MESSAGE: [&str; 4] = ["chats", "attachments", "payloadData", "attributedBody"];

const NEW_MESSAGE: &str = "new-message";
const CHANGE_EVENTS: [&str; 2] = ["updated-message", "message-send-error"];
const GROUP_EVENTS: [&str; 6] = [
    "group-name-change",
    "participant-added",
    "participant-removed",
    "participant-left",
    "group-icon-changed",
    "group-icon-removed",
];

/// `encodeURIComponent`.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn enc(segment: &str) -> String {
    utf8_percent_encode(segment, COMPONENT).to_string()
}

/// The server URL as typed, with `http://` assumed when no scheme is given.
pub(crate) fn server_base(url: &str) -> Result<Url, String> {
    let trimmed = url.trim();
    Url::parse(trimmed)
        .ok()
        .filter(|url| url.has_host() && matches!(url.scheme(), "http" | "https" | "ws" | "wss"))
        .or_else(|| Url::parse(&format!("http://{trimmed}")).ok().filter(Url::has_host))
        .ok_or_else(|| format!("Invalid server URL \"{trimmed}\""))
}

/// One connection per request, used for nothing else and never made again: only then does a
/// connection that failed mean that nothing was sent. A redirect would be a second one,
/// after a server that has the whole message. What asks what the server looks like goes this
/// way too: a connection that was open already can lead to where the address no longer does.
fn single_use_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .connect_timeout(SEND_CONNECT_TIMEOUT)
        .build()
        .expect("a TLS backend")
}

fn no_data() -> TransportError {
    TransportError::Server { status: 200, message: "The server sent no data".into() }
}

fn network(err: reqwest::Error) -> TransportError {
    TransportError::Network(describe(err))
}

/// reqwest puts the URL, password included, in its message; the cause chain says what went wrong.
pub(crate) fn describe(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut message = err.to_string();
    let mut source = std::error::Error::source(&err);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// A file that cannot be read has nothing to send.
fn unreadable(err: std::io::Error) -> TransportError {
    TransportError::Unsent(err.to_string())
}

/// Everything a contact shows but the photo, whatever order the server lists them in.
fn contacts_fingerprint(contacts: &[RawContact]) -> u64 {
    contacts.iter().fold(contacts.len() as u64, |sum, contact| {
        let mut hasher = DefaultHasher::new();
        let addresses: Vec<&Option<String>> =
            contact.phone_numbers.iter().chain(&contact.emails).map(|entry| &entry.address).collect();
        (
            contact.id_string(),
            &contact.display_name,
            &contact.first_name,
            &contact.last_name,
            &contact.nickname,
            addresses,
        )
            .hash(&mut hasher);
        sum.wrapping_add(hasher.finish())
    })
}

/// `JSON.stringify` drops undefined keys; the server treats a null `partIndex` differently from none.
fn object(entries: Vec<(&str, Option<Value>)>) -> Value {
    Value::Object(entries.into_iter().filter_map(|(key, value)| Some((key.to_owned(), value?))).collect::<Map<_, _>>())
}

#[derive(Deserialize)]
struct Envelope<T> {
    #[serde(default)]
    status: Option<Value>,
    #[serde(default)]
    message: Option<Value>,
    data: Option<T>,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
    #[serde(default)]
    encrypted: Option<bool>,
}

impl<T> Envelope<T> {
    fn status(&self) -> Option<u16> {
        self.status.as_ref().and_then(Value::as_u64).and_then(|status| u16::try_from(status).ok())
    }

    /// The error a failed or encrypted envelope stands for.
    fn failure(&self, http: reqwest::StatusCode) -> Option<TransportError> {
        let status = self.status().unwrap_or(http.as_u16());
        if self.encrypted == Some(true) {
            // "Encrypt communications" makes the server wrap every payload in its AES envelope.
            return Some(TransportError::Server {
                status,
                message: "Turn off \"Encrypt communications\" in the BlueBubbles server settings".into(),
            });
        }
        if http.is_success() && self.status().is_none_or(|status| status < 400) {
            return None;
        }
        let message = self
            .error
            .as_ref()
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .or_else(|| self.message.as_ref().and_then(Value::as_str))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Request failed (status {})", http.as_u16()));
        Some(TransportError::Server { status, message })
    }
}

fn read_envelope<T: DeserializeOwned>(http: reqwest::StatusCode, bytes: &[u8]) -> TransportResult<Envelope<T>> {
    let body = repair_lone_surrogates(bytes);
    match serde_json::from_slice::<Envelope<T>>(&body) {
        Ok(envelope) => match envelope.failure(http) {
            Some(err) => Err(err),
            None => Ok(envelope),
        },
        Err(shape) => match serde_json::from_slice::<Envelope<IgnoredAny>>(&body) {
            Ok(envelope) => Err(envelope.failure(http).unwrap_or_else(|| TransportError::Server {
                status: http.as_u16(),
                message: format!("Unexpected response from the server: {shape}"),
            })),
            Err(_) => Err(TransportError::Network(format!("Request failed (status {})", http.as_u16()))),
        },
    }
}

enum Body {
    None,
    Json(Value),
    Form(reqwest::multipart::Form),
}

/// `scheduledFor` comes back as an ISO string, not the epoch number that was sent.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawScheduledMessage {
    id: Value,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    scheduled_for: Value,
}

impl RawScheduledMessage {
    fn id_string(&self) -> String {
        match &self.id {
            Value::String(id) => id.clone(),
            other => other.to_string(),
        }
    }
}

fn to_scheduled_message(raw: &RawScheduledMessage) -> Option<ScheduledMessage> {
    let send_at = match &raw.scheduled_for {
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text).ok()?.timestamp_millis(),
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().map(|value| value as i64))?,
        _ => return None,
    };
    let text = |key: &str| raw.payload.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    Some(ScheduledMessage { id: raw.id_string(), chat_guid: text("chatGuid"), text: text("message"), send_at })
}

/// packages/server/src/server/api/privateApi/eventHandlers/PrivateApiFaceTimeStatusHandler.ts
#[derive(Deserialize)]
struct RawFaceTimeStatus {
    #[serde(default)]
    uuid: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    handle: Option<RawHandle>,
}

struct Connection {
    socket: SocketIo,
    pump: tokio::task::AbortHandle,
}

struct Inner {
    base: Url,
    password: String,
    attachments: Arc<AttachmentCache>,
    http: reqwest::Client,
    single_use: reqwest::Client,
    connection: Mutex<Option<Connection>>,
    contacts: RwLock<Arc<ContactIndex>>,
    contacts_seeded: AtomicBool,
    /// Fingerprint of the address book last read, None until one was. Held while one is being read.
    contacts_read: tokio::sync::Mutex<Option<u64>>,
    server_info: RwLock<Option<ServerInfo>>,
    listeners: Mutex<Vec<mpsc::UnboundedSender<TransportEvent>>>,
    /// `any;` chat guids on macOS 26 carry no service, and a message I sent has no
    /// handle to read one from, so every mapped chat records its service here.
    chat_services: RwLock<HashMap<String, Service>>,
    /// Handles by their row in chat.db, read when a group event names one by it.
    people: RwLock<People>,
    /// Group photos looked up this session, None for a group without one, so no chat is asked again every pass.
    icons: Mutex<HashMap<String, Option<String>>>,
    /// When rows were last skipped: one of them can have said that a group's photo
    /// changed, so a photo saved before this is asked for again. It is the date of
    /// a file beside them, for a relaunch to know as well.
    icons_doubted: Mutex<Option<SystemTime>>,
    icon_slots: Semaphore,
    avatars_ready: tokio::sync::OnceCell<()>,
}

#[derive(Default)]
struct People {
    by_row: HashMap<i64, RawHandle>,
    /// Rows that were not there when all of them were read, so they are not asked for every pass.
    gone: HashSet<i64>,
}

/// REST timeouts: 30 s, uploads and downloads 5 min. Downloads stream to
/// `<path>.part` then rename. Group icons: at most six in flight, 3 s each, 404s
/// remembered for the session. Contact avatars: four decoded at a time.
pub struct BlueBubblesTransport {
    inner: Arc<Inner>,
}

impl BlueBubblesTransport {
    pub fn new(options: BlueBubblesOptions, http: reqwest::Client) -> Self {
        let doubted = std::fs::metadata(avatars_beside(&options.attachments_dir).join(ICONS_DOUBTED))
            .and_then(|file| file.modified())
            .ok();
        let base =
            server_base(&options.url).unwrap_or_else(|_| Url::parse("http://invalid.invalid").expect("static URL"));
        BlueBubblesTransport {
            inner: Arc::new(Inner {
                base,
                password: options.password,
                attachments: AttachmentCache::new(options.attachments_dir),
                http,
                single_use: single_use_client(),
                connection: Mutex::new(None),
                contacts: RwLock::new(Arc::new(ContactIndex::default())),
                contacts_seeded: AtomicBool::new(false),
                contacts_read: tokio::sync::Mutex::new(None),
                server_info: RwLock::new(None),
                listeners: Mutex::new(Vec::new()),
                chat_services: RwLock::new(HashMap::new()),
                people: RwLock::new(People::default()),
                icons: Mutex::new(HashMap::new()),
                icons_doubted: Mutex::new(doubted),
                icon_slots: Semaphore::new(ICON_SLOTS),
                avatars_ready: tokio::sync::OnceCell::new(),
            }),
        }
    }
}

impl Inner {
    fn emit(&self, event: TransportEvent) {
        let mut listeners = self.listeners.lock();
        listeners.retain(|listener| listener.send(event.clone()).is_ok());
    }

    fn url(&self, path: &str, query: &[(&str, String)]) -> Url {
        let mut url = self.base.clone();
        url.set_path(&format!("/api/v1{path}"));
        url.set_fragment(None);
        url.set_query(None);
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("password", &self.password);
            for (key, value) in query {
                pairs.append_pair(key, value);
            }
        }
        url
    }

    /// The envelope's `data`, None when the server sent none.
    async fn request<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Body,
    ) -> TransportResult<Option<T>> {
        self.request_within(method, path, query, body, REQUEST_TIMEOUT).await
    }

    async fn request_within<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Body,
        timeout: Duration,
    ) -> TransportResult<Option<T>> {
        self.envelope(&self.http, method, path, query, body, timeout).await.map(|envelope| envelope.data)
    }

    #[allow(clippy::too_many_arguments)]
    async fn envelope<T: DeserializeOwned>(
        &self,
        client: &reqwest::Client,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Body,
        timeout: Duration,
    ) -> TransportResult<Envelope<T>> {
        let mut builder = client.request(method, self.url(path, query));
        builder = match body {
            Body::None => builder.timeout(timeout),
            Body::Json(json) => builder.timeout(timeout).json(&json),
            Body::Form(form) => builder.timeout(timeout).multipart(form),
        };
        let response = builder.send().await.map_err(network)?;
        let http = response.status();
        let bytes = response.bytes().await.map_err(network)?;
        read_envelope(http, &bytes)
    }

    async fn data<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, String)],
        body: Body,
    ) -> TransportResult<T> {
        self.request(method, path, query, body).await?.ok_or_else(no_data)
    }

    /// A read on a connection of its own.
    async fn fresh<T: DeserializeOwned>(&self, path: &str) -> TransportResult<T> {
        self.envelope(&self.single_use, reqwest::Method::GET, path, &[], Body::None, REQUEST_TIMEOUT)
            .await?
            .data
            .ok_or_else(no_data)
    }

    /// A POST that changes something and says what came of it.
    async fn send<T: DeserializeOwned>(&self, path: &str, body: Body, timeout: Duration) -> TransportResult<T> {
        self.once(reqwest::Method::POST, path, body, timeout)
            .await?
            .ok_or_else(|| TransportError::Network("The server sent no data".into()))
    }

    /// A request that cannot be taken back: it goes out once, and an error says whether it may have arrived.
    async fn once<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Body,
        timeout: Duration,
    ) -> TransportResult<Option<T>> {
        let request = self.single_use.request(method, self.url(path, &[])).timeout(timeout);
        let request = match body {
            Body::None => request,
            Body::Json(json) => request.json(&json),
            Body::Form(form) => request.multipart(form),
        };
        let response = request
            .send()
            .await
            .map_err(|err| if err.is_connect() { TransportError::Unsent(describe(err)) } else { network(err) })?;
        let http = response.status();
        if http.is_redirection() {
            return Err(TransportError::Network(format!(
                "The server pointed to another address (status {})",
                http.as_u16()
            )));
        }
        let bytes = response.bytes().await.map_err(network)?;
        match read_envelope(http, &bytes).map(|envelope| envelope.data) {
            Err(TransportError::Server { message, .. }) if message.contains("already queued") => {
                Err(TransportError::Queued(message))
            }
            // A success that cannot be read is a request that worked with its answer lost.
            Err(TransportError::Server { status, message }) if status < 400 => Err(TransportError::Network(message)),
            other => other,
        }
    }

    /// One `POST /message/query`, and how many messages match it beyond its limit.
    async fn query_messages(
        &self,
        clause: WhereClause,
        with: &[&str],
        sort: &str,
        limit: u32,
        offset: u32,
    ) -> TransportResult<(Vec<RawMessage>, u64)> {
        self.query_messages_on(&self.http, clause, with, sort, limit, offset).await
    }

    async fn query_messages_on(
        &self,
        client: &reqwest::Client,
        clause: WhereClause,
        with: &[&str],
        sort: &str,
        limit: u32,
        offset: u32,
    ) -> TransportResult<(Vec<RawMessage>, u64)> {
        let body = json!({ "with": with, "where": [clause.to_json()], "sort": sort, "limit": limit, "offset": offset });
        let envelope: Envelope<Vec<RawMessage>> = self
            .envelope(client, reqwest::Method::POST, "/message/query", &[], Body::Json(body), REQUEST_TIMEOUT)
            .await?;
        let rows = envelope.data.unwrap_or_default();
        let total = envelope.metadata.as_ref().and_then(|metadata| metadata.get("total")).and_then(Value::as_u64);
        Ok((
            rows,
            total.ok_or_else(|| TransportError::Server {
                status: 200,
                message: "The server did not count the messages".into(),
            })?,
        ))
    }

    async fn guid_at(&self, row: i64) -> TransportResult<Option<String>> {
        let (rows, _) = self
            .query_messages_on(
                &self.single_use,
                WhereClause::new("message.ROWID = :row", Some(json!({ "row": row }))),
                &[],
                "ASC",
                1,
                0,
            )
            .await?;
        Ok(rows.into_iter().next().map(|raw| raw.guid))
    }

    async fn call(&self, method: reqwest::Method, path: &str, body: Body) -> TransportResult<()> {
        self.once::<IgnoredAny>(method, path, body, REQUEST_TIMEOUT).await.map(|_| ())
    }

    async fn fetch_server_info(&self) -> TransportResult<ServerInfo> {
        let raw: RawServerInfo = self.fresh("/server/info").await?;
        Ok(to_server_info(&raw))
    }

    fn send_method(&self) -> &'static str {
        match &*self.server_info.read() {
            Some(info) if info.private_api && info.helper_connected => "private-api",
            _ => "apple-script",
        }
    }

    fn contacts(&self) -> Arc<ContactIndex> {
        self.contacts.read().clone()
    }

    fn chat_service(&self, chat_guid: Option<&str>) -> Option<Service> {
        chat_guid.and_then(|guid| self.chat_services.read().get(guid).copied())
    }

    /// Cached attachment paths for a page of messages.
    async fn resolve_attachment_paths<'a>(
        &self,
        messages: impl IntoIterator<Item = &'a RawMessage>,
    ) -> HashMap<String, PathBuf> {
        let attachments = messages.into_iter().flat_map(|message| message.attachments.iter().flatten());
        let plan = |attachment: &RawAttachment| {
            download_plan(
                attachment.transfer_name.as_deref(),
                attachment.mime_type.as_deref(),
                attachment.is_sticker.unwrap_or(false),
            )
        };
        self.attachments
            .resolve(attachments.map(|attachment| (attachment.guid.clone(), plan(attachment))).collect())
            .await
    }

    /// The people added to or removed from a group by `raws`. Someone who was
    /// removed is in no chat's list, so the handles themselves are asked for.
    async fn people_in<'a>(&self, raws: impl IntoIterator<Item = &'a RawMessage>) -> HashMap<i64, RawHandle> {
        let rows: Vec<i64> = raws
            .into_iter()
            .filter(|raw| raw.item_type == 1 && raw.other_handle > 0)
            .map(|raw| raw.other_handle)
            .collect();
        let known = |people: &People| {
            rows.iter().filter_map(|row| Some((*row, people.by_row.get(row)?.clone()))).collect::<HashMap<_, _>>()
        };
        {
            let people = self.people.read();
            if rows.iter().all(|row| people.by_row.contains_key(row) || people.gone.contains(row)) {
                return known(&people);
            }
        }
        match self.fetch_people().await {
            Ok(by_row) => {
                let mut people = self.people.write();
                people.gone.extend(rows.iter().filter(|row| !by_row.contains_key(row)));
                people.by_row = by_row;
            }
            Err(err) => tracing::warn!("BlueBubbles: failed to load the handles: {}", scrub(err)),
        }
        known(&self.people.read())
    }

    async fn fetch_people(&self) -> TransportResult<HashMap<i64, RawHandle>> {
        let mut people = HashMap::new();
        let mut offset = 0;
        loop {
            let body = json!({ "limit": PAGE_LIMIT, "offset": offset });
            let page: Vec<RawHandle> = self.data(reqwest::Method::POST, "/handle/query", &[], Body::Json(body)).await?;
            offset += page.len();
            let (last, before) = (page.len() < PAGE_LIMIT as usize, people.len());
            people.extend(page.into_iter().map(|handle| (handle.original_rowid, handle)));
            // A page with nobody new on it is a server that does not page.
            if last || people.len() == before {
                return Ok(people);
            }
        }
    }

    async fn map_messages(&self, raws: &[RawMessage], chat_guid: Option<&str>) -> Vec<Message> {
        let paths = self.resolve_attachment_paths(raws).await;
        let people = self.people_in(raws).await;
        let contacts = self.contacts();
        raws.iter()
            .map(|raw| {
                let resolved =
                    raw.chats.as_ref().and_then(|chats| chats.first()).map(|chat| chat.guid.as_str()).or(chat_guid);
                let options = MapOptions {
                    contacts: Some(&contacts),
                    attachment_paths: Some(&paths),
                    chat_service: self.chat_service(resolved),
                    chat_icon: None,
                    people: Some(&people),
                };
                to_message(raw, chat_guid, &options)
            })
            .collect()
    }

    async fn map_message(&self, raw: &RawMessage, chat_guid: Option<&str>) -> Message {
        self.map_messages(std::slice::from_ref(raw), chat_guid).await.remove(0)
    }

    async fn map_chats(&self, raws: &[RawChat]) -> Vec<Chat> {
        let paths = self.resolve_attachment_paths(raws.iter().filter_map(|chat| chat.last_message.as_deref())).await;
        let people = self.people_in(raws.iter().filter_map(|chat| chat.last_message.as_deref())).await;
        let icons = join_all(
            raws.iter()
                .map(|raw| async move { if raw.style == 43 { self.fetch_chat_icon(&raw.guid).await } else { None } }),
        )
        .await;
        let contacts = self.contacts();
        let chats: Vec<Chat> = raws
            .iter()
            .zip(icons)
            .map(|(raw, chat_icon)| {
                let options = MapOptions {
                    contacts: Some(&contacts),
                    attachment_paths: Some(&paths),
                    people: Some(&people),
                    chat_service: None,
                    chat_icon,
                };
                to_chat(raw, &options)
            })
            .collect();
        let mut services = self.chat_services.write();
        for chat in &chats {
            services.insert(chat.guid.clone(), chat.service);
        }
        chats
    }

    async fn get_chat(&self, chat_guid: &str) -> TransportResult<Chat> {
        let query = [("with", "participants".to_owned())];
        let raw: RawChat =
            self.data(reqwest::Method::GET, &format!("/chat/{}", enc(chat_guid)), &query, Body::None).await?;
        Ok(self.map_chats(std::slice::from_ref(&raw)).await.remove(0))
    }

    fn avatars_dir(&self) -> PathBuf {
        avatars_beside(self.attachments.dir())
    }

    async fn ensure_avatars_dir(&self) -> std::io::Result<()> {
        self.avatars_ready.get_or_try_init(|| tokio::fs::create_dir_all(self.avatars_dir())).await.map(|_| ())
    }

    /// The photo as Contacts hands it over is kept as the change marker for the square cut.
    /// A list fetched without photos keeps whatever this client saved last time.
    async fn save_contact_avatar(&self, raw: &RawContact, with_avatars: bool) -> Option<String> {
        let id = raw.id_string();
        file_of(&self.avatars_dir(), &id, "").ok()?;
        let path = self.avatars_dir().join(format!("contact-{id}.jpg"));
        let square = self.avatars_dir().join(format!("contact-{id}.png"));
        if !with_avatars {
            return if Self::exists(&square).await {
                Some(path_string(&square))
            } else if Self::exists(&path).await {
                Some(path_string(&path))
            } else {
                None
            };
        }
        let encoded: String = raw.avatar.as_deref()?.chars().filter(|c| !c.is_whitespace()).collect();
        if encoded.is_empty() {
            return None;
        }
        let engine = &base64::engine::general_purpose::STANDARD;
        let bytes = engine
            .decode(&encoded)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded.trim_end_matches('=')))
            .ok()?;
        let unchanged = tokio::fs::metadata(&path).await.is_ok_and(|info| info.len() == bytes.len() as u64);
        if unchanged && tokio::fs::try_exists(&square).await.unwrap_or(false) {
            return Some(path_string(&square));
        }
        self.ensure_avatars_dir().await.ok()?;
        tokio::fs::write(&path, &bytes).await.ok()?;
        Some(write_square(&path, &square).await.unwrap_or_else(|| path_string(&path)))
    }

    /// The list with photos runs to megabytes and takes seconds over a tunnel, so it gets the
    /// transfer timeout. Whether the photos came with it is the second value.
    async fn fetch_raw_contacts(&self) -> TransportResult<(Vec<RawContact>, bool)> {
        let with_avatars = self
            .request_within(
                reqwest::Method::GET,
                "/contact",
                &[("extraProperties", "avatar".to_owned())],
                Body::None,
                TRANSFER_TIMEOUT,
            )
            .await;
        match with_avatars {
            Ok(Some(contacts)) => Ok((contacts, true)),
            // extraProperties=avatar is an opt-in some server builds reject.
            Ok(None) | Err(TransportError::Server { .. }) => {
                Ok((self.data(reqwest::Method::GET, "/contact", &[], Body::None).await?, false))
            }
            Err(err) => {
                tracing::warn!("BlueBubbles: contact photos failed ({}), keeping the cached ones", scrub(&err));
                Ok((self.data(reqwest::Method::GET, "/contact", &[], Body::None).await?, false))
            }
        }
    }

    async fn map_contacts(&self, raw: Vec<RawContact>, with_avatars: bool) -> Vec<Contact> {
        futures_util::stream::iter(raw)
            .map(|item| async move {
                let avatar = self.save_contact_avatar(&item, with_avatars).await;
                to_contact(&item, avatar)
            })
            .buffered(CONTACT_AVATARS)
            .collect()
            .await
    }

    /// Reads the address book with its photos and hands it on. An empty one is a
    /// Mac still loading its contacts, or one that withdrew the permission, and
    /// takes no names away.
    async fn read_contacts(&self, read: &mut Option<u64>) -> TransportResult<()> {
        let (raw, with_avatars) = self.fetch_raw_contacts().await?;
        *read = Some(contacts_fingerprint(&raw));
        if raw.is_empty() && !self.contacts().is_empty() {
            tracing::warn!("BlueBubbles: the Mac has no contacts, keeping the last ones");
            return Ok(());
        }
        let contacts = self.map_contacts(raw, with_avatars).await;
        *self.contacts.write() = Arc::new(ContactIndex::new(&contacts));
        self.emit(TransportEvent::Contacts(contacts));
        Ok(())
    }

    /// The list without photos is a hundredth of the one with, so that is what gets compared.
    async fn refresh_contacts(&self) -> TransportResult<()> {
        let Ok(mut read) = self.contacts_read.try_lock() else { return Ok(()) };
        if read.is_some() {
            let raw: Vec<RawContact> = self.data(reqwest::Method::GET, "/contact", &[], Body::None).await?;
            if *read == Some(contacts_fingerprint(&raw)) {
                return Ok(());
            }
        }
        self.read_contacts(&mut read).await
    }

    async fn exists(path: &Path) -> bool {
        tokio::fs::try_exists(path).await.unwrap_or(false)
    }

    /// Every cut of a group's photo on disk. The name carries the content, since
    /// the window keeps a decoded picture for as long as its path stays the same.
    async fn icon_files(&self, chat_guid: &str) -> Vec<PathBuf> {
        let stem = format!("chat-{}", sha1_hex(chat_guid));
        let mut files = Vec::new();
        if let Ok(mut entries) = tokio::fs::read_dir(self.avatars_dir()).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                if entry.file_name().to_string_lossy().starts_with(&stem) {
                    files.push(entry.path());
                }
            }
        }
        files
    }

    async fn doubt_icons(&self) {
        let marker = self.avatars_dir().join(ICONS_DOUBTED);
        let written = async {
            self.ensure_avatars_dir().await?;
            tokio::fs::write(&marker, b"").await?;
            tokio::fs::metadata(&marker).await?.modified()
        }
        .await;
        if let Err(error) = &written {
            tracing::warn!("group photos: {}", scrub(error));
        }
        *self.icons_doubted.lock() = Some(written.unwrap_or_else(|_| SystemTime::now()));
        self.icons.lock().clear();
    }

    async fn icon_is_current(&self, file: &str) -> bool {
        let Some(doubted) = *self.icons_doubted.lock() else { return true };
        tokio::fs::metadata(file).await.and_then(|file| file.modified()).is_ok_and(|saved| saved > doubted)
    }

    /// The group has another photo now, or none.
    async fn forget_chat_icon(&self, chat_guid: &str) {
        for file in self.icon_files(chat_guid).await {
            let _ = tokio::fs::remove_file(file).await;
        }
        self.icons.lock().remove(chat_guid);
    }

    /// `GET /chat/:guid/icon` 404s for a group with no photo, and a slow icon must never hold up the chat list.
    async fn fetch_chat_icon(&self, chat_guid: &str) -> Option<String> {
        let known = || self.icons.lock().get(chat_guid).cloned();
        if let Some(known) = known() {
            return known;
        }
        let files = self.icon_files(chat_guid).await;
        let saved = files
            .iter()
            .find(|file| file.extension().is_some_and(|extension| extension == "png"))
            .or(files.first())
            .map(|file| path_string(file));
        if let Some(saved) = &saved
            && self.icon_is_current(saved).await
        {
            self.icons.lock().insert(chat_guid.to_owned(), Some(saved.clone()));
            return Some(saved.clone());
        }
        let doubted = *self.icons_doubted.lock();
        let _slot = self.icon_slots.acquire().await.ok()?;
        if let Some(known) = known() {
            return known;
        }
        let url = self.url(&format!("/chat/{}/icon", enc(chat_guid)), &[]);
        let fetched = tokio::time::timeout(ICON_TIMEOUT, async {
            let response = self.http.get(url).timeout(ICON_TIMEOUT).send().await.ok()?;
            let status = response.status();
            let bytes = if status.is_success() { response.bytes().await.ok() } else { None };
            Some((status, bytes))
        })
        .await
        .ok()
        .flatten();
        // Without an answer the photo from last time stands, and the next pass asks again.
        let Some((status, bytes)) = fetched else { return saved };
        // An answer from before the doubt says nothing about it.
        if *self.icons_doubted.lock() != doubted {
            return saved;
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            self.forget_chat_icon(chat_guid).await;
            self.icons.lock().insert(chat_guid.to_owned(), None);
            return None;
        }
        let Some(bytes) = bytes.map(|bytes| bytes.to_vec()) else { return saved };
        self.ensure_avatars_dir().await.ok()?;
        let name = format!("chat-{}-{}", sha1_hex(chat_guid), &sha1_hex(&bytes)[..12]);
        let path = self.avatars_dir().join(format!("{name}.jpg"));
        tokio::fs::write(&path, &bytes).await.ok()?;
        let icon = write_square(&path, &self.avatars_dir().join(format!("{name}.png")))
            .await
            .unwrap_or_else(|| path_string(&path));
        for old in files.iter().filter(|file| file.file_stem().is_none_or(|stem| stem.to_string_lossy() != name)) {
            let _ = tokio::fs::remove_file(old).await;
        }
        self.icons.lock().insert(chat_guid.to_owned(), Some(icon.clone()));
        Some(icon)
    }

    async fn refresh_server_info(self: Arc<Self>) {
        match self.fetch_server_info().await {
            Ok(info) => {
                *self.server_info.write() = Some(info.clone());
                self.emit(TransportEvent::Server(info));
            }
            Err(err) => tracing::error!("BlueBubbles: failed to refresh server info: {}", scrub(err)),
        }
    }

    fn online(self: &Arc<Self>) {
        self.emit(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
        tokio::spawn(self.clone().refresh_server_info());
    }

    fn offline(&self, error: String) {
        self.emit(TransportEvent::Connection { status: ConnectionStatus::Offline, error: Some(error) });
    }

    async fn open_socket(self: &Arc<Self>) -> TransportResult<()> {
        // A retry after a failed attempt must not leave the old socket reconnecting beside the new one.
        let previous = self.connection.lock().take();
        if let Some(previous) = previous {
            previous.pump.abort();
            previous.socket.close().await;
        }
        let (socket, events) = SocketIo::connect(self.base.as_str(), &self.password).await.map_err(|err| {
            TransportError::Network(match err {
                super::socket::SocketError::Io(message) => message,
                other => other.to_string(),
            })
        })?;
        self.online();
        let pump = tokio::spawn(pump(Arc::downgrade(self), events)).abort_handle();
        *self.connection.lock() = Some(Connection { socket, pump });
        Ok(())
    }

    fn socket(&self) -> Option<SocketIo> {
        self.connection.lock().as_ref().map(|connection| connection.socket.clone())
    }

    async fn handle_event(self: &Arc<Self>, name: &str, args: Vec<Value>) {
        let Some(data) = args.into_iter().next() else {
            return;
        };
        let changed = CHANGE_EVENTS.contains(&name);
        if name == NEW_MESSAGE || changed || GROUP_EVENTS.contains(&name) {
            let raw: RawMessage = match serde_json::from_value(data) {
                Ok(raw) => raw,
                Err(err) => {
                    tracing::error!("BlueBubbles: failed to handle \"{name}\": {}", scrub(err));
                    return;
                }
            };
            let message = self.map_message(&raw, None).await;
            let chat_guid = message.chat_guid.clone();
            if changes_icon(&raw) {
                self.forget_chat_icon(&chat_guid).await;
            }
            self.emit(if changed { TransportEvent::MessageChanged(message) } else { TransportEvent::Message(message) });
            if GROUP_EVENTS.contains(&name) {
                let inner = self.clone();
                let name = name.to_owned();
                tokio::spawn(async move {
                    match inner.get_chat(&chat_guid).await {
                        Ok(chat) => inner.emit(TransportEvent::Chat(chat)),
                        Err(err) => tracing::error!("BlueBubbles: failed to handle \"{name}\": {}", scrub(err)),
                    }
                });
            }
            return;
        }
        match name {
            "chat-read-status-changed" => {
                if let (Some(chat_guid), Some(read)) =
                    (data.get("chatGuid").and_then(Value::as_str), data.get("read").and_then(Value::as_bool))
                {
                    self.emit(TransportEvent::Read { chat_guid: chat_guid.to_owned(), read });
                }
            }
            "typing-indicator" => {
                if let (Some(chat_guid), Some(typing)) =
                    (data.get("guid").and_then(Value::as_str), data.get("display").and_then(Value::as_bool))
                {
                    self.emit(TransportEvent::Typing { chat_guid: chat_guid.to_owned(), typing });
                }
            }
            "ft-call-status-changed" => {
                let Ok(raw) = serde_json::from_value::<RawFaceTimeStatus>(data) else {
                    return;
                };
                // Outgoing, answered and unknown are not worth an event.
                let status = match raw.status.as_str() {
                    "incoming" => FaceTimeStatus::Incoming,
                    "disconnected" => FaceTimeStatus::Ended,
                    _ => return,
                };
                let contacts = self.contacts();
                self.emit(TransportEvent::FaceTime {
                    call_uuid: raw.uuid,
                    status,
                    from: raw.handle.as_ref().map(|handle| to_handle(handle, Some(&contacts))),
                    can_answer: status == FaceTimeStatus::Incoming,
                });
            }
            // With "FaceTime Calling" off: a JSON string naming the caller, with no call uuid to answer.
            "incoming-facetime" => {
                let parsed = match &data {
                    Value::String(text) => serde_json::from_str::<Value>(text).unwrap_or(Value::Null),
                    other => other.clone(),
                };
                let caller = parsed.get("caller").and_then(Value::as_str).filter(|caller| !caller.is_empty());
                let contacts = self.contacts();
                let from = caller.map(|address| {
                    let raw = RawHandle {
                        original_rowid: 0,
                        address: address.to_owned(),
                        service: "iMessage".into(),
                        country: None,
                        uncanonicalized_id: None,
                    };
                    to_handle(&raw, Some(&contacts))
                });
                self.emit(TransportEvent::FaceTime {
                    call_uuid: String::new(),
                    status: FaceTimeStatus::Incoming,
                    from,
                    can_answer: false,
                });
            }
            _ => {}
        }
    }
}

/// Socket events in arrival order; only the chat refetch after a group event runs beside it.
#[async_trait]
impl AttachmentSource for Inner {
    async fn download(&self, guid: &str, original: bool, target: &Path, progress: &OnProgress) -> TransportResult<()> {
        let url = self.url(&format!("/attachment/{}/download", enc(guid)), &[("original", original.to_string())]);
        let response = self.http.get(url).timeout(TRANSFER_TIMEOUT).send().await.map_err(network)?;
        let status = response.status();
        if !status.is_success() {
            return Err(TransportError::Server {
                status: status.as_u16(),
                message: format!("Failed to download attachment (status {})", status.as_u16()),
            });
        }
        stream_to(response, target, progress, network).await
    }
}

async fn pump(inner: Weak<Inner>, mut events: mpsc::UnboundedReceiver<SocketEvent>) {
    while let Some(event) = events.recv().await {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        match event {
            SocketEvent::Connected => {
                // Photos are not part of what `refresh_contacts` compares, so a reconnect reads them again.
                let reader = inner.clone();
                tokio::spawn(async move { *reader.contacts_read.lock().await = None });
                inner.online();
            }
            SocketEvent::ConnectError(error) | SocketEvent::Disconnected(error) => inner.offline(error),
            SocketEvent::Event { name, args } => inner.handle_event(&name, args).await,
        }
    }
}

/// One `POST /message/query` where clause.
#[derive(Clone, Debug, PartialEq)]
pub struct WhereClause {
    pub statement: String,
    pub args: Option<Value>,
}

impl WhereClause {
    fn new(statement: &str, args: Option<Value>) -> Self {
        WhereClause { statement: statement.to_owned(), args }
    }

    /// The server refuses a clause without `args`, also when it takes none.
    fn to_json(&self) -> Value {
        json!({ "statement": self.statement, "args": self.args.clone().unwrap_or_else(|| json!({})) })
    }
}

/// A group photo set or removed.
fn changes_icon(raw: &RawMessage) -> bool {
    raw.item_type == 3 && matches!(raw.group_action_type, 1 | 2)
}

/// chat.db counts nanoseconds from 2001.
fn cocoa_nanos(ms: Millis) -> i64 {
    (ms - 978_307_200_000).max(0) * 1_000_000
}

/// Edits and unsends have their own columns from macOS 13 on.
fn changed_since(since: Millis, until: Option<Millis>, macos_major: u32) -> WhereClause {
    let columns: &[&str] =
        if macos_major >= 13 { &["read", "delivered", "edited", "retracted"] } else { &["read", "delivered"] };
    let within = |column: &&str| match until {
        Some(_) => format!("(message.date_{column} > :since AND message.date_{column} <= :until)"),
        None => format!("message.date_{column} > :since"),
    };
    let statement = columns.iter().map(within).collect::<Vec<_>>().join(" OR ");
    let args = object(vec![
        ("since", Some(json!(cocoa_nanos(since)))),
        ("until", until.map(|until| json!(cocoa_nanos(until)))),
    ]);
    WhereClause::new(&format!("({statement})"), Some(args))
}

/// Search filters to where clauses. Dates stay in the top-level `after`/`before` fields (Cocoa epoch in chat.db).
/// Column and alias names are the server's TypeORM ones (message, handle, chat, attachment);
/// `chat` is joined because the search always asks for "chats".
pub fn build_search_where(filters: &SearchFilters) -> Vec<WhereClause> {
    let mut clauses = Vec::new();
    if filters.from_me {
        clauses.push(WhereClause::new("message.is_from_me = :fromMe", Some(json!({ "fromMe": 1 }))));
    }
    if !filters.senders.is_empty() {
        clauses.push(WhereClause::new("handle.id IN (:...senders)", Some(json!({ "senders": filters.senders }))));
    }
    match filters.attachments {
        Some(AttachmentFilter::Image) => clauses.push(WhereClause::new("attachment.mime_type LIKE 'image/%'", None)),
        Some(AttachmentFilter::Video) => clauses.push(WhereClause::new("attachment.mime_type LIKE 'video/%'", None)),
        Some(AttachmentFilter::File) => clauses.push(WhereClause::new(
            "attachment.mime_type IS NOT NULL AND attachment.mime_type NOT LIKE 'image/%' AND attachment.mime_type NOT LIKE 'video/%'",
            None,
        )),
        None => {}
    }
    if filters.links {
        clauses.push(WhereClause::new(
            "(message.balloon_bundle_id = :linkBundle OR message.text LIKE :linkText)",
            Some(json!({ "linkBundle": "com.apple.messages.URLBalloonProvider", "linkText": "%http%" })),
        ));
    }
    if let Some(chat_guids) = &filters.chat_guids {
        clauses.push(if chat_guids.is_empty() {
            WhereClause::new("1 = 0", None)
        } else {
            WhereClause::new("chat.guid IN (:...chatGuids)", Some(json!({ "chatGuids": chat_guids })))
        });
    }
    clauses
}

fn service_name(service: Service) -> &'static str {
    match service {
        Service::IMessage => "iMessage",
        Service::Sms => "SMS",
        Service::Rcs => "RCS",
    }
}

fn file_part(upload: Upload, name: String) -> reqwest::multipart::Part {
    reqwest::multipart::Part::bytes(upload.bytes).file_name(name)
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

#[async_trait]
impl MessageTable for BlueBubblesTransport {
    /// Whoever asks skips the rows up to it, or has another table in front of them,
    /// so the group photos and the handle rows are asked for again.
    async fn latest_row(&self) -> TransportResult<RowCursor> {
        self.inner.doubt_icons().await;
        *self.inner.people.write() = People::default();
        let totals: Value = self.inner.fresh("/server/statistics/totals").await?;
        let mut cursor = RowCursor { row: totals.get("messages").and_then(Value::as_i64).unwrap_or(0), guid: None };
        loop {
            let beyond = WhereClause::new("message.ROWID > :row", Some(json!({ "row": cursor.row })));
            let (rows, _) =
                self.inner.query_messages_on(&self.inner.single_use, beyond, &[], "DESC", PAGE_LIMIT, 0).await?;
            let Some(top) = rows.into_iter().max_by_key(|raw| raw.original_rowid) else { break };
            if top.original_rowid <= cursor.row {
                break;
            }
            cursor = RowCursor { row: top.original_rowid, guid: Some(top.guid) };
        }
        if cursor.guid.is_none() {
            cursor.guid = self.inner.guid_at(cursor.row).await?;
        }
        Ok(cursor)
    }

    async fn guid_at(&self, row: i64) -> TransportResult<Option<String>> {
        self.inner.guid_at(row).await
    }

    async fn rows_since(&self, cursor: &RowCursor) -> TransportResult<Option<u64>> {
        if cursor.guid.is_some() && self.inner.guid_at(cursor.row).await? != cursor.guid {
            return Ok(None);
        }
        let beyond = WhereClause::new("message.ROWID > :row", Some(json!({ "row": cursor.row })));
        let (_, total) = self.inner.query_messages(beyond, &["chats"], "ASC", 1, 0).await?;
        Ok(Some(total))
    }

    async fn load_rows(&self, after: i64, through: i64) -> TransportResult<Vec<StoredMessage>> {
        let range = WhereClause::new(
            "message.ROWID > :after AND message.ROWID <= :through",
            Some(json!({ "after": after, "through": through })),
        );
        let limit = u32::try_from(through - after).unwrap_or(PAGE_LIMIT).min(PAGE_LIMIT);
        let (mut raw, _) = self.inner.query_messages(range, &FULL_MESSAGE, "ASC", limit, 0).await?;
        raw.sort_by_key(|raw| raw.original_rowid);
        let messages = self.inner.map_messages(&raw, None).await;
        for (_, message) in raw.iter().zip(&messages).filter(|(raw, _)| changes_icon(raw)) {
            self.inner.forget_chat_icon(&message.chat_guid).await;
        }
        Ok(raw.iter().zip(messages).map(|(raw, message)| StoredMessage { row: raw.original_rowid, message }).collect())
    }

    async fn changed_messages(
        &self,
        since: Millis,
        until: Option<Millis>,
        limit: u32,
        offset: u32,
    ) -> TransportResult<Page<Message>> {
        let major = macos_major(self.inner.server_info.read().as_ref());
        let (raw, total) =
            self.inner.query_messages(changed_since(since, until, major), &FULL_MESSAGE, "DESC", limit, offset).await?;
        Ok(Page {
            has_more: !raw.is_empty() && u64::from(offset) + (raw.len() as u64) < total,
            items: self.inner.map_messages(&raw, None).await,
        })
    }
}

#[async_trait]
impl Transport for BlueBubblesTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::BlueBubbles
    }

    fn table(&self) -> Option<&dyn MessageTable> {
        Some(self)
    }

    async fn connect(&self) -> TransportResult<ServerInfo> {
        let inner = &self.inner;
        inner.emit(TransportEvent::Connection { status: ConnectionStatus::Connecting, error: None });
        let result: TransportResult<ServerInfo> = async {
            let info = inner.fetch_server_info().await?;
            *inner.server_info.write() = Some(info.clone());
            inner.emit(TransportEvent::Server(info.clone()));

            // The contact list carries every avatar as base64, so it is the slow
            // request. With a seeded index the socket opens first; only a cold start waits for names.
            let loader = inner.clone();
            let contacts = tokio::spawn(async move {
                let mut read = loader.contacts_read.lock().await;
                if let Err(err) = loader.read_contacts(&mut read).await {
                    tracing::error!("BlueBubbles: failed to load contacts: {}", scrub(err));
                }
            });
            if !inner.contacts_seeded.load(Ordering::Acquire) {
                let _ = contacts.await;
            }
            inner.open_socket().await?;
            Ok(info)
        }
        .await;
        if let Err(err) = &result {
            inner.offline(err.to_string());
        }
        result
    }

    async fn disconnect(&self) {
        let connection = self.inner.connection.lock().take();
        if let Some(connection) = connection {
            connection.pump.abort();
            let was_connected = connection.socket.is_connected();
            connection.socket.close().await;
            if was_connected {
                self.inner.offline("io client disconnect".into());
            }
        }
    }

    async fn server_info(&self) -> TransportResult<ServerInfo> {
        self.inner.fetch_server_info().await
    }

    fn subscribe(&self) -> mpsc::UnboundedReceiver<TransportEvent> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.inner.listeners.lock().push(sender);
        receiver
    }

    fn seed_contacts(&self, contacts: &[Contact]) {
        if contacts.is_empty() {
            return;
        }
        *self.inner.contacts.write() = Arc::new(ContactIndex::new(contacts));
        self.inner.contacts_seeded.store(true, Ordering::Release);
    }

    async fn list_chats(&self, options: ListChatsOptions) -> TransportResult<Page<Chat>> {
        let limit = options.limit.unwrap_or(200);
        let offset = options.offset.unwrap_or(0);
        // Participants come back by default; "lastmessage" also flips the sort.
        let body =
            json!({ "with": ["participants", "lastmessage"], "sort": "lastmessage", "limit": limit, "offset": offset });
        let raw: Vec<RawChat> = self.inner.data(reqwest::Method::POST, "/chat/query", &[], Body::Json(body)).await?;
        let has_more = raw.len() == limit as usize;
        Ok(Page { items: self.inner.map_chats(&raw).await, has_more })
    }

    async fn get_chat(&self, chat_guid: &str) -> TransportResult<Chat> {
        self.inner.get_chat(chat_guid).await
    }

    async fn load_messages(&self, chat_guid: &str, options: LoadMessagesOptions) -> TransportResult<Page<Message>> {
        // The bare "payloadData" is ignored on this route, and attributedBody is
        // only matched under the prefixed name on some builds, so both go.
        let mut query = vec![
            ("with", "attachments,message.payloadData,message.attributedBody,attributedBody".to_owned()),
            ("sort", "DESC".to_owned()),
            ("limit", options.limit.to_string()),
        ];
        if let Some(before) = options.before {
            query.push(("before", before.to_string()));
        }
        if options.offset > 0 {
            query.push(("offset", options.offset.to_string()));
        }
        let raw: Vec<RawMessage> = self
            .inner
            .data(reqwest::Method::GET, &format!("/chat/{}/message", enc(chat_guid)), &query, Body::None)
            .await?;
        let has_more = raw.len() == options.limit as usize;
        let mut items = self.inner.map_messages(&raw, Some(chat_guid)).await;
        items.sort_by_key(|message| message.date);
        Ok(Page { items, has_more })
    }

    /// The server has no "highest row" to ask for. The message count is never past
    /// it, since row numbers are not reused, and what lies beyond is one page.
    async fn messages_by_guid(&self, guids: &[String]) -> TransportResult<Vec<Message>> {
        let these = WhereClause::new("message.guid IN (:...guids)", Some(json!({ "guids": guids })));
        let limit = u32::try_from(guids.len()).unwrap_or(PAGE_LIMIT).min(PAGE_LIMIT);
        let (raw, _) = self.inner.query_messages(these, &FULL_MESSAGE, "DESC", limit, 0).await?;
        Ok(self.inner.map_messages(&raw, None).await)
    }

    async fn search_messages(&self, query: &str, filters: &SearchFilters) -> TransportResult<Vec<Message>> {
        let mut clauses: Vec<Value> = build_search_where(filters).iter().map(WhereClause::to_json).collect();
        if !query.is_empty() {
            clauses.push(json!({ "statement": "message.text LIKE :text COLLATE NOCASE", "args": { "text": format!("%{query}%") } }));
        }
        let body = object(vec![
            ("with", Some(json!(FULL_MESSAGE))),
            ("sort", Some(Value::from("DESC"))),
            ("limit", Some(Value::from(filters.limit.unwrap_or(50)))),
            ("chatGuid", filters.chat_guid.clone().map(Value::from)),
            ("after", filters.after.map(Value::from)),
            ("before", filters.before.map(Value::from)),
            ("where", (!clauses.is_empty()).then_some(Value::Array(clauses))),
        ]);
        let raw: Vec<RawMessage> =
            self.inner.data(reqwest::Method::POST, "/message/query", &[], Body::Json(body)).await?;
        Ok(self.inner.map_messages(&raw, filters.chat_guid.as_deref()).await)
    }

    async fn list_contacts(&self) -> TransportResult<Vec<Contact>> {
        let (raw, with_avatars) = self.inner.fetch_raw_contacts().await?;
        Ok(self.inner.map_contacts(raw, with_avatars).await)
    }

    async fn refresh_contacts(&self) -> TransportResult<()> {
        self.inner.refresh_contacts().await
    }

    async fn send_text(
        &self,
        _: Cleared,
        chat_guid: &str,
        text: &str,
        options: SendTextOptions,
    ) -> TransportResult<Message> {
        let replying = options.reply_to.is_some();
        let body = object(vec![
            ("chatGuid", Some(Value::from(chat_guid))),
            ("message", Some(Value::from(text))),
            ("method", Some(Value::from(self.inner.send_method()))),
            ("tempGuid", options.temp_guid.map(Value::from)),
            ("effectId", options.effect.map(Value::from)),
            ("subject", options.subject.map(Value::from)),
            ("selectedMessageGuid", options.reply_to.map(Value::from)),
            ("partIndex", replying.then(|| Value::from(0))),
        ]);
        let raw: RawMessage = self.inner.send("/message/text", Body::Json(body), SEND_TEXT_TIMEOUT).await?;
        Ok(self.inner.map_message(&raw, Some(chat_guid)).await)
    }

    async fn prepare_attachment(&self, path: &Path) -> TransportResult<Upload> {
        let fitted = crate::gif::fit_for_send(path, self.inner.attachments.dir()).await;
        Upload::read(&fitted).await.map_err(unreadable)
    }

    async fn send_attachment(
        &self,
        _: Cleared,
        chat_guid: &str,
        upload: Upload,
        options: SendAttachmentOptions,
    ) -> TransportResult<Message> {
        let name = options.name.unwrap_or_else(|| file_name(&upload.path));
        let mut form = reqwest::multipart::Form::new()
            .part("attachment", file_part(upload, name.clone()))
            .text("chatGuid", chat_guid.to_owned())
            .text("method", self.inner.send_method())
            .text("name", name);
        if let Some(temp_guid) = options.temp_guid {
            form = form.text("tempGuid", temp_guid);
        }
        if options.is_audio {
            form = form.text("isAudioMessage", "true");
        }
        let raw: RawMessage = self.inner.send("/message/attachment", Body::Form(form), SEND_ATTACHMENT_TIMEOUT).await?;
        Ok(self.inner.map_message(&raw, Some(chat_guid)).await)
    }

    async fn attachment_path(
        &self,
        attachment_guid: &str,
        options: AttachmentPathOptions,
        progress: OnProgress,
    ) -> TransportResult<PathBuf> {
        self.inner.attachments.fetch(self.inner.clone(), attachment_guid, options, progress).await
    }

    async fn create_chat(
        &self,
        _: Cleared,
        addresses: &[String],
        first_message: &str,
        service: Option<Service>,
    ) -> TransportResult<Chat> {
        let body = object(vec![
            ("addresses", Some(json!(addresses))),
            ("message", Some(Value::from(first_message))),
            ("service", service.map(|service| Value::from(service_name(service)))),
        ]);
        let raw: RawChat = self.inner.send("/chat/new", Body::Json(body), SEND_TEXT_TIMEOUT).await?;
        Ok(self.inner.map_chats(std::slice::from_ref(&raw)).await.remove(0))
    }

    async fn mark_read(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
        self.inner.call(reqwest::Method::POST, &format!("/chat/{}/read", enc(chat_guid)), Body::None).await
    }

    async fn delete_chat(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
        self.inner
            .once::<IgnoredAny>(
                reqwest::Method::DELETE,
                &format!("/chat/{}", enc(chat_guid)),
                Body::None,
                DELETE_TIMEOUT,
            )
            .await
            .map(|_| ())
    }

    async fn schedule_text(
        &self,
        _: Cleared,
        chat_guid: &str,
        text: &str,
        send_at: Millis,
    ) -> TransportResult<ScheduledMessage> {
        let body = json!({
            "type": "send-message",
            "payload": { "chatGuid": chat_guid, "message": text, "method": self.inner.send_method() },
            "scheduledFor": send_at,
            "schedule": { "type": "once" },
        });
        let raw: RawScheduledMessage = self.inner.send("/message/schedule", Body::Json(body), REQUEST_TIMEOUT).await?;
        Ok(to_scheduled_message(&raw).unwrap_or_else(|| ScheduledMessage {
            id: raw.id_string(),
            chat_guid: chat_guid.to_owned(),
            text: text.to_owned(),
            send_at,
        }))
    }

    async fn list_scheduled(&self) -> TransportResult<Vec<ScheduledMessage>> {
        let raw: Vec<RawScheduledMessage> =
            self.inner.data(reqwest::Method::GET, "/message/schedule", &[], Body::None).await?;
        Ok(raw.iter().filter(|item| item.kind == "send-message").filter_map(to_scheduled_message).collect())
    }

    async fn cancel_scheduled(&self, _: Cleared, id: &str) -> TransportResult<()> {
        self.inner.call(reqwest::Method::DELETE, &format!("/message/schedule/{}", enc(id)), Body::None).await
    }

    async fn react(
        &self,
        _: Cleared,
        chat_guid: &str,
        message_guid: &str,
        kind: TapbackKind,
        options: ReactOptions,
    ) -> TransportResult<()> {
        // A v2 server takes any emoji beside the name. A 1.x one checks the name against its fixed
        // list and refuses this one, which `Capabilities::emoji_reactions` keeps out of the UI.
        let emoji = options.emoji.filter(|_| kind == TapbackKind::Emoji);
        let reaction = if options.remove { format!("-{}", kind.as_str()) } else { kind.as_str().to_owned() };
        let body = object(vec![
            ("chatGuid", Some(Value::from(chat_guid))),
            ("selectedMessageGuid", Some(Value::from(message_guid))),
            ("reaction", Some(Value::from(reaction))),
            ("emoji", emoji.map(Value::from)),
            ("partIndex", options.part_index.map(Value::from)),
        ]);
        self.inner.call(reqwest::Method::POST, "/message/react", Body::Json(body)).await
    }

    async fn set_typing(&self, chat_guid: &str, typing: bool) -> TransportResult<()> {
        if typing {
            return self
                .inner
                .call(reqwest::Method::POST, &format!("/chat/{}/typing", enc(chat_guid)), Body::None)
                .await;
        }
        // Server 1.9.9's DELETE /chat/:guid/typing calls startTyping, so the
        // other side keeps the bubble; the socket route is wired to the real stop.
        let Some(socket) = self.inner.socket().filter(SocketIo::is_connected) else {
            return Ok(());
        };
        socket
            .emit_with_ack("stopped-typing", json!({ "chatGuid": chat_guid }), Duration::from_secs(5))
            .await
            .map(|_| ())
            .map_err(|err| TransportError::Network(err.to_string()))
    }

    async fn mark_unread(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
        self.inner.call(reqwest::Method::POST, &format!("/chat/{}/unread", enc(chat_guid)), Body::None).await
    }

    async fn edit_message(
        &self,
        _: Cleared,
        chat_guid: &str,
        message_guid: &str,
        text: &str,
        options: EditOptions,
    ) -> TransportResult<Message> {
        let body = object(vec![
            ("editedMessage", Some(Value::from(text))),
            (
                "backwardsCompatibilityMessage",
                Some(Value::from(options.backwards_compat_text.unwrap_or_else(|| text.to_owned()))),
            ),
            ("partIndex", options.part_index.map(Value::from)),
        ]);
        let raw: RawMessage =
            self.inner.send(&format!("/message/{}/edit", enc(message_guid)), Body::Json(body), REQUEST_TIMEOUT).await?;
        Ok(self.inner.map_message(&raw, Some(chat_guid)).await)
    }

    async fn unsend_message(
        &self,
        _: Cleared,
        _chat_guid: &str,
        message_guid: &str,
        part_index: Option<u32>,
    ) -> TransportResult<()> {
        let body = object(vec![("partIndex", part_index.map(Value::from))]);
        self.inner
            .call(reqwest::Method::POST, &format!("/message/{}/unsend", enc(message_guid)), Body::Json(body))
            .await
    }

    async fn rename_group(&self, _: Cleared, chat_guid: &str, name: &str) -> TransportResult<()> {
        self.inner
            .call(
                reqwest::Method::PUT,
                &format!("/chat/{}", enc(chat_guid)),
                Body::Json(json!({ "displayName": name })),
            )
            .await
    }

    async fn add_participant(&self, _: Cleared, chat_guid: &str, address: &str) -> TransportResult<()> {
        let path = format!("/chat/{}/participant/add", enc(chat_guid));
        self.inner.call(reqwest::Method::POST, &path, Body::Json(json!({ "address": address }))).await
    }

    async fn remove_participant(&self, _: Cleared, chat_guid: &str, address: &str) -> TransportResult<()> {
        let path = format!("/chat/{}/participant/remove", enc(chat_guid));
        self.inner.call(reqwest::Method::POST, &path, Body::Json(json!({ "address": address }))).await
    }

    async fn leave_group(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
        self.inner.call(reqwest::Method::POST, &format!("/chat/{}/leave", enc(chat_guid)), Body::None).await
    }

    async fn set_group_icon(&self, _: Cleared, chat_guid: &str, path: &Path) -> TransportResult<()> {
        let form = reqwest::multipart::Form::new()
            .part("icon", file_part(Upload::read(path).await.map_err(unreadable)?, file_name(path)));
        self.inner
            .once::<IgnoredAny>(
                reqwest::Method::POST,
                &format!("/chat/{}/icon", enc(chat_guid)),
                Body::Form(form),
                TRANSFER_TIMEOUT,
            )
            .await?;
        self.inner.forget_chat_icon(chat_guid).await;
        Ok(())
    }

    /// The helper answers "unknown" for a Focus the person does not share, the same as none from here.
    async fn focus_status(&self, address: &str) -> TransportResult<FocusStatus> {
        let data: Value =
            self.inner.data(reqwest::Method::GET, &format!("/handle/{}/focus", enc(address)), &[], Body::None).await?;
        Ok(match data.get("status").and_then(Value::as_str) {
            Some("silenced") => FocusStatus::Silenced,
            Some("none") => FocusStatus::None,
            _ => FocusStatus::Unknown,
        })
    }

    async fn notify_silenced(&self, _: Cleared, _chat_guid: &str, message_guid: &str) -> TransportResult<()> {
        self.inner.call(reqwest::Method::POST, &format!("/message/{}/notify", enc(message_guid)), Body::None).await
    }

    async fn create_facetime_link(&self, _: Cleared) -> TransportResult<String> {
        let data: Value = self.inner.send("/facetime/session", Body::None, REQUEST_TIMEOUT).await?;
        link(&data)
    }

    /// The Mac answers, mints a link, admits the first joiner and hangs up its own
    /// side about 15 s later (bluebubbles-helper#38); the link still joins from a browser.
    async fn answer_facetime(&self, _: Cleared, call_uuid: &str) -> TransportResult<String> {
        let data: Value =
            self.inner.send(&format!("/facetime/answer/{}", enc(call_uuid)), Body::None, REQUEST_TIMEOUT).await?;
        link(&data)
    }

    async fn leave_facetime(&self, _: Cleared, call_uuid: &str) -> TransportResult<()> {
        self.inner.call(reqwest::Method::POST, &format!("/facetime/leave/{}", enc(call_uuid)), Body::None).await
    }
}

fn link(data: &Value) -> TransportResult<String> {
    data.get("link")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| TransportError::Server { status: 200, message: "The server sent no FaceTime link".into() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Response, serve};

    fn filters() -> SearchFilters {
        SearchFilters::default()
    }

    #[test]
    fn no_filters_produces_no_clauses() {
        assert_eq!(build_search_where(&filters()), vec![]);
    }

    #[test]
    fn from_me() {
        assert_eq!(
            build_search_where(&SearchFilters { from_me: true, ..filters() }),
            vec![WhereClause::new("message.is_from_me = :fromMe", Some(json!({ "fromMe": 1 })))]
        );
    }

    #[test]
    fn senders_join_on_the_handle_table() {
        let senders = vec!["+14155550134".to_owned(), "alex@example.com".to_owned()];
        assert_eq!(
            build_search_where(&SearchFilters { senders: senders.clone(), ..filters() }),
            vec![WhereClause::new("handle.id IN (:...senders)", Some(json!({ "senders": senders })))]
        );
    }

    #[test]
    fn an_empty_senders_array_adds_no_clause() {
        assert_eq!(build_search_where(&SearchFilters { senders: vec![], ..filters() }), vec![]);
    }

    #[test]
    fn attachments_image_video_and_file() {
        let with = |kind| build_search_where(&SearchFilters { attachments: Some(kind), ..filters() });
        assert_eq!(with(AttachmentFilter::Image), vec![WhereClause::new("attachment.mime_type LIKE 'image/%'", None)]);
        assert_eq!(with(AttachmentFilter::Video), vec![WhereClause::new("attachment.mime_type LIKE 'video/%'", None)]);
        assert!(with(AttachmentFilter::File)[0].statement.contains("NOT LIKE 'image/%'"));
    }

    #[test]
    fn links_matches_a_link_preview_or_a_bare_url_in_the_text() {
        assert_eq!(
            build_search_where(&SearchFilters { links: true, ..filters() }),
            vec![WhereClause::new(
                "(message.balloon_bundle_id = :linkBundle OR message.text LIKE :linkText)",
                Some(json!({ "linkBundle": "com.apple.messages.URLBalloonProvider", "linkText": "%http%" })),
            )]
        );
    }

    #[test]
    fn chat_guids_filters_to_the_given_chats() {
        assert_eq!(
            build_search_where(&SearchFilters { chat_guids: Some(vec!["a".into(), "b".into()]), ..filters() }),
            vec![WhereClause::new("chat.guid IN (:...chatGuids)", Some(json!({ "chatGuids": ["a", "b"] })))]
        );
    }

    #[test]
    fn an_empty_chat_guids_array_returns_nothing_rather_than_everything() {
        assert_eq!(
            build_search_where(&SearchFilters { chat_guids: Some(vec![]), ..filters() }),
            vec![WhereClause::new("1 = 0", None)]
        );
    }

    #[test]
    fn filters_combine_into_one_clause_per_filter() {
        let clauses = build_search_where(&SearchFilters {
            from_me: true,
            attachments: Some(AttachmentFilter::Video),
            chat_guids: Some(vec!["a".into()]),
            ..filters()
        });
        assert_eq!(clauses.len(), 3);
        assert_eq!(
            clauses[2].to_json(),
            json!({ "statement": "chat.guid IN (:...chatGuids)", "args": { "chatGuids": ["a"] } })
        );
        assert_eq!(clauses[1].to_json(), json!({ "statement": "attachment.mime_type LIKE 'video/%'", "args": {} }));
    }

    #[test]
    fn changes_are_looked_up_in_apple_time_and_only_in_columns_that_exist() {
        let clause = changed_since(978_307_201_000, None, 15);
        assert_eq!(clause.args, Some(json!({ "since": 1_000_000_000_i64 })));
        assert!(clause.statement.contains("date_edited"));
        assert!(!changed_since(0, None, 12).statement.contains("date_edited"));
        let clause = changed_since(978_307_201_000, Some(978_307_202_000), 12);
        assert_eq!(clause.args, Some(json!({ "since": 1_000_000_000_i64, "until": 2_000_000_000_i64 })));
        let column = |name: &str| format!("(message.{name} > :since AND message.{name} <= :until)");
        assert_eq!(clause.statement, format!("({} OR {})", column("date_read"), column("date_delivered")));
    }

    #[test]
    fn server_base_assumes_http_and_keeps_https() {
        assert_eq!(server_base("mac.local:1234").unwrap().as_str(), "http://mac.local:1234/");
        assert_eq!(server_base(" https://x.ngrok.app ").unwrap().as_str(), "https://x.ngrok.app/");
        assert!(server_base("").is_err());
    }

    fn transport() -> BlueBubblesTransport {
        BlueBubblesTransport::new(
            BlueBubblesOptions {
                url: "http://mac.local:1234/ignored".into(),
                password: "p&w".into(),
                attachments_dir: "/cache/attachments".into(),
            },
            reqwest::Client::new(),
        )
    }

    fn transport_at(url: &str, dir: &Path) -> BlueBubblesTransport {
        BlueBubblesTransport::new(
            BlueBubblesOptions { url: url.into(), password: "p".into(), attachments_dir: dir.join("attachments") },
            reqwest::Client::new(),
        )
    }

    #[tokio::test]
    async fn a_new_group_photo_replaces_the_one_on_disk() {
        let photo = Arc::new(Mutex::new((200, b"first".to_vec())));
        let current = photo.clone();
        let server = serve(move |_| {
            let (status, bytes) = current.lock().clone();
            Response::bytes(status, &bytes)
        })
        .await;
        let dir = crate::dedupe::tests::TestDir::new("group-icon");
        let transport = transport_at(&server.url, &dir.join("cache"));
        let inner = &transport.inner;
        let first = inner.fetch_chat_icon("group").await.unwrap();
        assert_eq!(std::fs::read(&first).unwrap(), b"first");
        assert_eq!(
            transport_at(&server.url, &dir.join("cache")).inner.fetch_chat_icon("group").await,
            Some(first.clone())
        );
        assert_eq!(server.requests.lock().len(), 1);

        photo.lock().1 = b"second".to_vec();
        inner.handle_event("group-icon-changed", vec![json!({ "guid": "g", "dateCreated": 1, "itemType": 3, "groupActionType": 1, "chats": [{ "guid": "group" }] })]).await;
        let second = inner.fetch_chat_icon("group").await.unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read(&second).unwrap(), b"second");

        photo.lock().0 = 404;
        inner.forget_chat_icon("group").await;
        assert_eq!(inner.fetch_chat_icon("group").await, None);
    }

    #[tokio::test]
    async fn a_doubted_group_photo_stays_doubted_across_a_relaunch_until_the_server_answers() {
        let answer = Arc::new(Mutex::new((200, b"first".to_vec())));
        let current = answer.clone();
        let server = serve(move |request| {
            let (status, body) = current.lock().clone();
            if request.path().ends_with("/icon") {
                Response { content_type: "image/jpeg", ..Response::bytes(status, &body) }
            } else {
                Response::json(404, json!({ "status": 404 }))
            }
        })
        .await;
        let dir = crate::dedupe::tests::TestDir::new("icon-doubt");
        let launch = || transport_at(&server.url, &dir.join("cache"));
        let asked = || server.requests.lock().iter().filter(|request| request.path().ends_with("/icon")).count();
        let first = launch().inner.fetch_chat_icon("chat").await.unwrap();
        assert_eq!(launch().inner.fetch_chat_icon("chat").await.as_ref(), Some(&first));
        assert_eq!(asked(), 1);

        launch().inner.doubt_icons().await;
        *answer.lock() = (500, Vec::new());
        assert_eq!(launch().inner.fetch_chat_icon("chat").await.as_ref(), Some(&first));
        *answer.lock() = (200, b"second".to_vec());
        let second = launch().inner.fetch_chat_icon("chat").await.unwrap();
        assert_ne!(first, second);
        assert_eq!(launch().inner.fetch_chat_icon("chat").await, Some(second));
        assert_eq!(asked(), 3);

        launch().inner.doubt_icons().await;
        *answer.lock() = (404, Vec::new());
        assert_eq!(launch().inner.fetch_chat_icon("chat").await, None);
    }

    #[tokio::test]
    async fn asks_for_group_photos_again_once_rows_were_skipped() {
        let photo = Arc::new(Mutex::new((200, b"first".to_vec())));
        let current = photo.clone();
        let server = serve(move |request| {
            let (status, bytes) = current.lock().clone();
            match request.path() {
                "/api/v1/server/statistics/totals" => {
                    Response::json(200, json!({ "status": 200, "data": { "messages": 0 } }))
                }
                "/api/v1/message/query" => {
                    Response::json(200, json!({ "status": 200, "data": [], "metadata": { "total": 0 } }))
                }
                _ => Response::bytes(status, &bytes),
            }
        })
        .await;
        let dir = crate::dedupe::tests::TestDir::new("group-icon-skipped");
        let first = transport_at(&server.url, &dir.join("cache")).inner.fetch_chat_icon("group").await.unwrap();
        photo.lock().1 = b"second".to_vec();
        let transport = transport_at(&server.url, &dir.join("cache"));
        assert_eq!(transport.inner.fetch_chat_icon("group").await, Some(first.clone()));

        transport.latest_row().await.unwrap();
        photo.lock().0 = 500;
        assert_eq!(transport.inner.fetch_chat_icon("group").await, Some(first.clone()));
        photo.lock().0 = 200;
        let second = transport.inner.fetch_chat_icon("group").await.unwrap();
        assert_eq!(std::fs::read(&second).unwrap(), b"second");
        assert!(!Path::new(&first).exists());
    }

    #[tokio::test]
    async fn reads_messages_again_by_their_guids() {
        let asked = Arc::new(Mutex::new(Value::Null));
        let body = asked.clone();
        let server = serve(move |request| {
            *body.lock() = serde_json::from_slice(&request.body).unwrap();
            Response::json(200, json!({ "status": 200, "metadata": { "total": 1 }, "data": [{
                "originalROWID": 9, "guid": "photo", "text": "\u{fffc}", "isFromMe": false, "dateCreated": 1_700_000_000_000_i64,
                "chats": [{ "guid": "iMessage;-;+15555550100" }],
                "attachments": [{ "originalROWID": 1, "guid": "att", "uti": "public.jpeg", "mimeType": "image/jpeg", "totalBytes": 10, "transferName": "a.jpg" }],
            }] }))
        })
        .await;
        let dir = crate::dedupe::tests::TestDir::new("by-guid");
        let found = transport_at(&server.url, &dir.join("cache"))
            .messages_by_guid(&["photo".into(), "gone".into()])
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert!(!found[0].attachment_pending && found[0].attachments.len() == 1);
        let asked = asked.lock().clone();
        assert_eq!(
            asked["where"][0],
            json!({ "statement": "message.guid IN (:...guids)", "args": { "guids": ["photo", "gone"] } })
        );
        assert_eq!(asked["limit"], 2);
        assert!(asked["with"].as_array().unwrap().contains(&json!("attachments")));
    }

    #[tokio::test]
    async fn names_the_person_added_to_a_group_by_their_handle_row() {
        let server = serve(|request| match request.path() {
            "/api/v1/handle/query" => Response::json(
                200,
                json!({ "status": 200, "message": "Success", "data": [
                    { "originalROWID": 2, "address": "+15555550102", "service": "iMessage", "uncanonicalizedId": null, "country": "us" },
                    { "originalROWID": 7, "address": "+15555550107", "service": "iMessage", "uncanonicalizedId": null, "country": "us" },
                ], "metadata": { "total": 2, "offset": 0, "limit": 1000, "count": 2 } }),
            ),
            _ => Response::json(404, json!({ "status": 404, "message": "Not Found" })),
        })
        .await;
        let dir = crate::dedupe::tests::TestDir::new("group-join");
        let transport = transport_at(&server.url, &dir.join("cache"));
        let mut events = transport.subscribe();
        // What MessageSerializer.ts sends for `participant-added`.
        let added = json!({
            "originalROWID": 40, "guid": "added", "text": null, "attributedBody": null,
            "handle": { "originalROWID": 2, "address": "+15555550102", "service": "iMessage", "uncanonicalizedId": null, "country": "us" },
            "handleId": 2, "otherHandle": 7, "attachments": [], "subject": null, "error": 0, "dateCreated": 1_700_000_000_000_i64, "dateRead": null, "dateDelivered": null,
            "isFromMe": false, "isArchived": false, "itemType": 1, "groupTitle": null, "groupActionType": 0, "balloonBundleId": null, "associatedMessageGuid": null,
            "associatedMessageType": null, "expressiveSendStyleId": null, "threadOriginatorGuid": null, "hasPayloadData": false,
            "chats": [{ "originalROWID": 3, "guid": "iMessage;+;chat1", "style": 43, "chatIdentifier": "chat1", "isArchived": false, "displayName": "" }],
        });
        for _ in 0..2 {
            transport.inner.handle_event("participant-added", vec![added.clone()]).await;
            let Some(TransportEvent::Message(message)) = events.recv().await else { panic!("no message") };
            assert_eq!(message.sender.unwrap().address, "+15555550102");
            let Some(crate::model::GroupEvent::Join { who: Some(who) }) = message.group_event else {
                panic!("nobody joined")
            };
            assert_eq!(who.address, "+15555550107");
        }
        assert_eq!(server.requests.lock().iter().filter(|request| request.path() == "/api/v1/handle/query").count(), 1);
    }

    #[tokio::test]
    async fn reads_every_handle_page_once_and_does_not_ask_again_for_one_that_is_gone() {
        for repeats in [false, true] {
            let server = serve(move |request| {
                let offset = if repeats { 0 } else { request.json()["offset"].as_i64().unwrap() };
                // Two chats' worth of the same person: fewer people than rows.
                let rows: Vec<Value> = (offset..(offset + 1000).min(1500))
                    .map(|row| json!({ "originalROWID": if row < 2 { 1 } else { row }, "address": format!("+1555{row:07}"), "service": "iMessage" }))
                    .collect();
                Response::json(200, json!({ "status": 200, "message": "Success", "data": rows }))
            })
            .await;
            let dir = crate::dedupe::tests::TestDir::new("handles");
            let transport = transport_at(&server.url, &dir.join("cache"));
            let joined: RawMessage = serde_json::from_value(json!({ "originalROWID": 40, "guid": "added", "itemType": 1, "otherHandle": 9999, "dateCreated": 1, "isFromMe": false })).unwrap();
            for _ in 0..2 {
                assert!(transport.inner.people_in([&joined]).await.is_empty());
            }
            let offsets: Vec<i64> =
                server.requests.lock().iter().map(|request| request.json()["offset"].as_i64().unwrap()).collect();
            assert_eq!(offsets, [0, 1000]);
        }
    }

    #[tokio::test]
    async fn tells_a_refused_send_from_one_under_way_and_one_whose_answer_was_lost() {
        let answer = Arc::new(Mutex::new((200, Value::Null)));
        let current = answer.clone();
        let server = serve(move |_| {
            let (status, body) = current.lock().clone();
            Response::json(status, body)
        })
        .await;
        let dir = crate::dedupe::tests::TestDir::new("queued");
        let transport = transport_at(&server.url, &dir.join("cache"));
        let send = async |status: u16, body: Value| {
            *answer.lock() = (status, body);
            transport.send_text(Cleared::unchecked(), "chat", "hi", SendTextOptions::default()).await.unwrap_err()
        };
        let queued = json!({ "status": 400, "message": "bad", "error": { "message": "Message is already queued to be sent! (Temp GUID: t)" } });
        assert!(matches!(send(400, queued).await, TransportError::Queued(_)));
        assert!(matches!(
            send(400, json!({ "status": 400, "message": "No such chat" })).await,
            TransportError::Server { status: 400, .. }
        ));
        assert!(matches!(send(200, json!({ "status": 200, "message": "Success" })).await, TransportError::Network(_)));
        assert!(matches!(
            send(200, json!({ "status": 200, "message": "Success", "data": { "guid": 5 } })).await,
            TransportError::Network(_)
        ));
    }

    #[tokio::test]
    async fn only_a_connection_that_was_never_made_says_a_send_did_not_leave() {
        // Bound and not listening is a port that refuses and that nobody else gets.
        let held = tokio::net::TcpSocket::new_v4().unwrap();
        held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed = format!("http://{}", held.local_addr().unwrap());
        let dir = crate::dedupe::tests::TestDir::new("unsent");
        let nobody = transport_at(&closed, &dir.join("cache"));
        assert!(matches!(
            nobody.send_text(Cleared::unchecked(), "chat", "hi", SendTextOptions::default()).await,
            Err(TransportError::Unsent(_))
        ));

        type Answer = fn(&str) -> Response;
        let answers: [Answer; 5] = [
            |to| Response::redirect(303, to),
            |to| Response::redirect(307, to),
            |_| Response { status: 302, ..Response::json(302, json!({ "status": 400, "message": "No" })) },
            |_| Response::lost(),
            |_| {
                Response::json(200, json!({ "status": 200, "message": "Success", "data": { "guid": "g" } })).cut_short()
            },
        ];
        for (index, answer) in answers.into_iter().enumerate() {
            let to = closed.clone();
            let server = serve(move |_| answer(&to)).await;
            let transport = transport_at(&server.url, &dir.join("cache"));
            let sent = [
                transport.send_text(Cleared::unchecked(), "chat", "hi", SendTextOptions::default()).await.map(|_| ()),
                transport.create_chat(Cleared::unchecked(), &["+15555550100".into()], "hi", None).await.map(|_| ()),
                transport.schedule_text(Cleared::unchecked(), "chat", "hi", 0).await.map(|_| ()),
            ];
            assert!(sent.iter().all(|sent| matches!(sent, Err(TransportError::Network(_)))), "{index}: {sent:?}");
            assert_eq!(server.requests.lock().len(), 3, "{index}");
        }
    }

    #[tokio::test]
    async fn tells_a_new_message_from_a_change_to_one() {
        let dir = crate::dedupe::tests::TestDir::new("changes");
        let transport = transport_at("http://127.0.0.1:1", &dir.join("cache"));
        let mut events = transport.subscribe();
        let message =
            json!({ "guid": "g", "text": "hi", "dateCreated": 1, "isFromMe": false, "chats": [{ "guid": "chat" }] });
        for name in ["new-message", "updated-message", "message-send-error"] {
            transport.inner.handle_event(name, vec![message.clone()]).await;
            let event = events.recv().await.unwrap();
            assert_eq!(matches!(event, TransportEvent::Message(_)), name == "new-message", "{name}");
            assert_eq!(matches!(event, TransportEvent::MessageChanged(_)), name != "new-message", "{name}");
        }
    }

    #[test]
    fn rest_urls_carry_the_password_and_encode_guids() {
        let url =
            transport().inner.url(&format!("/chat/{}/message", enc("any;-;+15555550100")), &[("limit", "10".into())]);
        assert_eq!(
            url.as_str(),
            "http://mac.local:1234/api/v1/chat/any%3B-%3B%2B15555550100/message?password=p%26w&limit=10"
        );
        assert_eq!(transport().inner.avatars_dir(), PathBuf::from("/cache/avatars"));
    }

    #[test]
    fn envelopes_unwrap_to_data_or_the_servers_message() {
        let ok: Envelope<Vec<u32>> =
            serde_json::from_str(r#"{"status":200,"message":"Success","data":[1,2]}"#).unwrap();
        assert!(ok.failure(reqwest::StatusCode::OK).is_none());
        assert_eq!(ok.data, Some(vec![1, 2]));
        let failed: Envelope<IgnoredAny> = serde_json::from_str(
            r#"{"status":404,"message":"Not found","error":{"type":"Database Error","message":"Chat does not exist"}}"#,
        )
        .unwrap();
        assert_eq!(
            failed.failure(reqwest::StatusCode::NOT_FOUND),
            Some(TransportError::Server { status: 404, message: "Chat does not exist".into() })
        );
        let encrypted: Envelope<IgnoredAny> =
            serde_json::from_str(r#"{"status":200,"encrypted":true,"data":"abc"}"#).unwrap();
        assert!(
            matches!(encrypted.failure(reqwest::StatusCode::OK), Some(TransportError::Server { message, .. }) if message.contains("Encrypt communications"))
        );
    }

    #[test]
    fn scheduled_messages_read_iso_and_epoch_dates() {
        let raw: RawScheduledMessage = serde_json::from_value(json!({
            "id": 7, "type": "send-message", "payload": { "chatGuid": "c", "message": "hi", "method": "apple-script" },
            "scheduledFor": "2026-09-25T10:00:00.000Z", "schedule": { "type": "once" }, "status": "pending",
        }))
        .unwrap();
        let scheduled = to_scheduled_message(&raw).unwrap();
        assert_eq!(scheduled.id, "7");
        assert_eq!(scheduled.send_at, 1_790_330_400_000);
        let epoch: RawScheduledMessage =
            serde_json::from_value(json!({ "id": "8", "type": "send-message", "payload": {}, "scheduledFor": 5 }))
                .unwrap();
        assert_eq!(to_scheduled_message(&epoch).unwrap().send_at, 5);
    }

    #[test]
    fn optional_body_fields_are_left_out_not_null() {
        assert_eq!(object(vec![("a", Some(Value::from(1))), ("partIndex", None)]), json!({ "a": 1 }));
    }

    #[tokio::test]
    async fn a_contact_list_without_photos_keeps_the_ones_already_saved() {
        let dir = crate::dedupe::tests::TestDir::new("avatars");
        let transport = BlueBubblesTransport::new(
            BlueBubblesOptions {
                url: "http://mac.local:1234".into(),
                password: "p".into(),
                attachments_dir: dir.join("attachments"),
            },
            reqwest::Client::new(),
        );
        let raw: RawContact =
            serde_json::from_value(json!({ "id": "1", "displayName": "Riley", "avatar": "aGVsbG8=" })).unwrap();
        let saved = transport.inner.save_contact_avatar(&raw, true).await.unwrap();
        let bare: RawContact = serde_json::from_value(json!({ "id": "1", "displayName": "Riley" })).unwrap();
        assert_eq!(transport.inner.save_contact_avatar(&bare, false).await, Some(saved));
        assert_eq!(transport.inner.save_contact_avatar(&bare, true).await, None);

        let outside: RawContact =
            serde_json::from_value(json!({ "id": "/../../out", "displayName": "Riley", "avatar": "aGVsbG8=" }))
                .unwrap();
        std::fs::create_dir_all(dir.join("avatars/contact-")).unwrap();
        assert_eq!(transport.inner.save_contact_avatar(&outside, true).await, None);
        assert!(!dir.join("out.jpg").exists());
    }

    #[test]
    fn a_contact_fingerprint_moves_with_a_name_or_a_number_and_not_with_the_order() {
        let read = |value: Value| contacts_fingerprint(&serde_json::from_value::<Vec<RawContact>>(value).unwrap());
        let casey = json!({ "id": "1", "displayName": "Casey", "phoneNumbers": [{ "address": "+15555550100" }] });
        let drew = json!({ "id": "2", "displayName": "Drew", "emails": [{ "address": "drew@example.com" }] });
        let before = read(json!([casey, drew]));
        assert_eq!(before, read(json!([drew, casey])));
        assert_ne!(before, read(json!([casey])));
        assert_ne!(
            before,
            read(json!([casey, { "id": "2", "displayName": "Drew B", "emails": [{ "address": "drew@example.com" }] }]))
        );
        assert_ne!(
            before,
            read(json!([casey, { "id": "2", "displayName": "Drew", "emails": [{ "address": "drew@example.org" }] }]))
        );
    }

    /// Read-only calls against the server in `~/.config/messages/config.json`:
    /// server info, a few chats, one page of messages, every search filter, one
    /// attachment download, then 30 s of socket events. Prints counts and event
    /// names only. `cargo test -p messages-core live_server -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn live_server() {
        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| dirs::home_dir().unwrap().join(".config"));
        let config: Value =
            serde_json::from_slice(&std::fs::read(config_dir.join("messages/config.json")).unwrap()).unwrap();
        let url = config["server"]["url"].as_str().unwrap().to_owned();
        let password = config["server"]["password"].as_str().unwrap().to_owned();
        let dir = crate::dedupe::tests::TestDir::new("live");
        let transport = BlueBubblesTransport::new(
            BlueBubblesOptions { url, password, attachments_dir: dir.join("attachments") },
            reqwest::Client::new(),
        );
        let mut events = transport.subscribe();

        let started = std::time::Instant::now();
        let info = transport.connect().await.unwrap();
        println!(
            "connected in {:?}: server {} macOS {:?} private_api {} helper {}",
            started.elapsed(),
            info.version,
            info.macos_version,
            info.private_api,
            info.helper_connected
        );

        let chats = transport.list_chats(ListChatsOptions { limit: Some(10), offset: None }).await.unwrap();
        let groups = chats.items.iter().filter(|chat| chat.is_group).count();
        let icons = chats.items.iter().filter(|chat| chat.icon.is_some()).count();
        println!(
            "chats: {} (groups {groups}, icons {icons}), services {:?}",
            chats.items.len(),
            chats.items.iter().map(|chat| chat.service).collect::<Vec<_>>()
        );

        let first = &chats.items[0];
        let page = transport
            .load_messages(&first.guid, LoadMessagesOptions { limit: 10, before: None, offset: 0 })
            .await
            .unwrap();
        let sorted = page.items.windows(2).all(|pair| pair[0].date <= pair[1].date);
        println!(
            "page: {} messages, has_more {}, ascending {sorted}, with parts {}",
            page.items.len(),
            page.has_more,
            page.items.iter().filter(|m| m.parts.is_some()).count()
        );

        let now = chrono::Utc::now().timestamp_millis();
        let sweep = transport
            .search_messages(
                "",
                &SearchFilters { after: Some(now - 7 * 24 * 3_600_000), limit: Some(10), ..Default::default() },
            )
            .await
            .unwrap();
        println!("search: {} messages since a week ago", sweep.len());
        let contacts = transport.list_contacts().await.unwrap();
        let everyone = transport.list_chats(ListChatsOptions { limit: Some(200), offset: None }).await.unwrap().items;
        let named = everyone.iter().flat_map(|chat| &chat.participants).find_map(|handle| handle.name.clone());
        let mut queries: Vec<String> =
            ["has:photo", "has:video", "has:file", "has:link", "from:me", "in:nobody-by-this-name"]
                .map(str::to_owned)
                .to_vec();
        queries.extend(named.map(|name| format!("from:\"{name}\"")));
        let shared: Vec<Arc<Chat>> = everyone.into_iter().map(Arc::new).collect();
        for query in queries {
            let context = crate::search::SearchContext { contacts: &contacts, chats: &shared };
            let (text, filters) =
                crate::search::resolve_search_query(&crate::search::parse_search_query(&query), &context);
            let found = transport.search_messages(&text, &SearchFilters { limit: Some(20), ..filters }).await.unwrap();
            println!("search {}: {} messages", query.split('"').next().unwrap(), found.len());
        }

        let attachment = chats
            .items
            .iter()
            .filter_map(|chat| chat.last_message.as_ref())
            .chain(page.items.iter())
            .chain(sweep.iter())
            .flat_map(|message| message.attachments.iter())
            .find(|attachment| attachment.bytes < 20_000_000);
        if let Some(attachment) = attachment {
            let options = AttachmentPathOptions {
                name: Some(attachment.name.clone()),
                mime: Some(attachment.mime.clone()),
                sticker: attachment.is_sticker,
            };
            let path = transport.attachment_path(&attachment.guid, options, Arc::new(|_| {})).await.unwrap();
            let size = std::fs::metadata(&path).unwrap().len();
            let header = crate::image::image_size(&path.to_string_lossy()).await;
            println!(
                "attachment {} ({}): {size} bytes, header size {header:?}, server size {:?}x{:?}",
                attachment.mime, attachment.bytes, attachment.width, attachment.height
            );
        } else {
            println!("attachment: none in the sample");
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut seen = Vec::new();
        while let Ok(Some(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
            seen.push(match event {
                TransportEvent::Connection { status, error } => format!("connection {status:?} {error:?}"),
                TransportEvent::Server(_) => "server".into(),
                TransportEvent::MessageChanged(_) => "message changed".into(),
                TransportEvent::Message(message) => {
                    format!("message reaction={} attachments={}", message.reaction.is_some(), message.attachments.len())
                }
                TransportEvent::Chat(_) => "chat".into(),
                TransportEvent::ChatRemoved { .. } => "chat removed".into(),
                TransportEvent::Contacts(list) => format!(
                    "contacts {} photos {}",
                    list.len(),
                    list.iter().filter(|contact| contact.avatar.is_some()).count()
                ),
                TransportEvent::Typing { typing, .. } => format!("typing {typing}"),
                TransportEvent::Read { read, .. } => format!("read {read}"),
                TransportEvent::FaceTime { status, .. } => format!("facetime {status:?}"),
                other => panic!("BlueBubbles tells no {other:?}"),
            });
        }
        println!("events over the run: {seen:?}");
        transport.disconnect().await;
    }
}
