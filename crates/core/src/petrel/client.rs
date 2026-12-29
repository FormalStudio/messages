use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use petrel_proto as proto;
use proto::{ErrorCode, Part, Position, SendState};
use reqwest::{Method, StatusCode, header};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use super::map::{downloads, from_kind, to_chat, to_contact, to_friends, to_message, to_scheduled, to_server_info};
use super::{Server, describe};
use crate::attachments::{
    AttachmentCache, AttachmentSource, TRANSFER_TIMEOUT, avatars_beside, path_string, stream_to, write_square,
};
use crate::contacts::ContactIndex;
use crate::dedupe::sha1_hex;
use crate::findmy::{FriendLocation, MapSnapshotRequest};
use crate::model::{Chat, Contact, FocusStatus, Message, Millis, ScheduledMessage, ServerInfo, Service, TapbackKind};
use crate::store::now_ms;
use crate::transport::*;

#[derive(Clone)]
pub struct PetrelOptions {
    pub server: Server,
    pub attachments_dir: PathBuf,
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The server answers a send after half a minute at most, with how far it is.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(45);
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(20 * 60);
const ASK_AGAIN: Duration = Duration::from_secs(1);
/// The most messages one page of the server holds, and the most guids or addresses one request names.
const SERVER_PAGE: u32 = 500;
const SERVER_LIST: usize = 200;
/// The longest name of a file the server takes, in bytes.
const FILE_NAME: usize = 200;
/// The server forgets a send that is over after 30 days. Nearly that long ago, one it does not know
/// can have been sent.
const REMEMBERED: Millis = 25 * 24 * 3_600_000;
/// Every photo is a full RGBA bitmap while it is cut square.
const PICTURES: usize = 4;

pub(super) struct Inner {
    pub(super) server: Server,
    pub(super) http: reqwest::Client,
    attachments: Arc<AttachmentCache>,
    contacts: RwLock<Arc<ContactIndex>>,
    /// The version of the address book last read. Held while it is being read.
    book: tokio::sync::Mutex<Option<String>>,
    pictures: Pictures,
    listeners: Mutex<Vec<mpsc::UnboundedSender<TransportEvent>>>,
    /// Everything up to here was told.
    pub(super) reached: Mutex<Option<StreamPoint>>,
    stream: Mutex<Option<AbortHandle>>,
}

/// The photos of contacts and groups, cut square. The name of the file says whose it is and
/// which version, since the window keeps a decoded picture as long as its path stays the same.
struct Pictures {
    dir: PathBuf,
    /// Read from the disk once.
    here: tokio::sync::OnceCell<Mutex<HashSet<String>>>,
    /// Asked for in this session, so one that cannot be shown is not asked for again.
    asked: Mutex<HashSet<String>>,
}

impl Pictures {
    fn name(kind: &str, whose: &str, version: &str) -> String {
        format!("{kind}-{}-{}.png", sha1_hex(whose), &sha1_hex(version)[..12])
    }

    async fn here(&self) -> &Mutex<HashSet<String>> {
        let read = || async {
            let mut names = HashSet::new();
            if let Ok(mut entries) = tokio::fs::read_dir(&self.dir).await {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    names.insert(entry.file_name().to_string_lossy().into_owned());
                }
            }
            Mutex::new(names)
        };
        self.here.get_or_init(read).await
    }

    async fn find(&self, name: &str) -> Option<String> {
        self.here().await.lock().contains(name).then(|| path_string(&self.dir.join(name)))
    }

    /// Puts `bytes` in the place of the versions before it.
    async fn put(&self, name: &str, bytes: Vec<u8>) -> Option<String> {
        tokio::fs::create_dir_all(&self.dir).await.ok()?;
        let (square, whole) = (self.dir.join(name), self.dir.join(format!("{name}.{:x}.part", fastrand::u64(..))));
        tokio::fs::write(&whole, &bytes).await.ok()?;
        let path = write_square(&whole, &square).await;
        let _ = tokio::fs::remove_file(&whole).await;
        let path = path?;
        let whose = &name[..name.rfind('-')? + 1];
        let old: Vec<String> = {
            let mut here = self.here().await.lock();
            let old = here.iter().filter(|other| other.starts_with(whose) && *other != name).cloned().collect();
            here.retain(|other| !other.starts_with(whose));
            here.insert(name.to_owned());
            old
        };
        for name in old {
            let _ = tokio::fs::remove_file(self.dir.join(name)).await;
        }
        Some(path)
    }
}

/// Tells a failure that says nothing left from one that leaves it open.
fn lost(error: reqwest::Error) -> TransportError {
    if error.is_connect() { TransportError::Unsent(describe(error)) } else { TransportError::Network(describe(error)) }
}

/// For what changes nothing: whether it left does not matter.
fn unanswered(error: TransportError) -> TransportError {
    match error {
        TransportError::Unsent(error) => TransportError::Network(error),
        other => other,
    }
}

/// The error an answer stands for that is no success. One the server did not mean to give says
/// nothing about how far it came.
fn refusal(status: StatusCode, body: &[u8]) -> TransportError {
    match serde_json::from_slice::<proto::Failure>(body) {
        Ok(proto::Failure { error }) if error.code == ErrorCode::Unauthorized => TransportError::Server {
            status: status.as_u16(),
            message: "The Mac no longer accepts this pairing link.".into(),
        },
        Ok(proto::Failure { error }) if !matches!(error.code, ErrorCode::Internal | ErrorCode::Unknown) => {
            TransportError::Server { status: status.as_u16(), message: error.message }
        }
        Ok(proto::Failure { error }) => TransportError::Network(error.message),
        Err(_) if status.is_redirection() => {
            TransportError::Network(format!("The server pointed to another address (status {})", status.as_u16()))
        }
        Err(_) => TransportError::Network(format!("Request failed (status {})", status.as_u16())),
    }
}

async fn answer(request: reqwest::RequestBuilder) -> TransportResult<Vec<u8>> {
    let response = request.send().await.map_err(lost)?;
    let status = response.status();
    let bytes = response.bytes().await.map_err(|error| TransportError::Network(describe(error)))?;
    if status.is_success() { Ok(bytes.into()) } else { Err(refusal(status, &bytes)) }
}

fn unreadable(error: serde_json::Error) -> String {
    format!("Unexpected response from the server: {error}")
}

impl Inner {
    pub(super) fn emit(&self, event: TransportEvent) {
        self.listeners.lock().retain(|listener| listener.send(event.clone()).is_ok());
    }

    fn request(&self, method: Method, path: &[&str], query: &[(&str, String)]) -> reqwest::RequestBuilder {
        self.server.request(&self.http, method, path, query).timeout(REQUEST_TIMEOUT)
    }

    pub(super) async fn read<T: DeserializeOwned>(
        &self,
        path: &[&str],
        query: &[(&str, String)],
    ) -> TransportResult<T> {
        let bytes = answer(self.request(Method::GET, path, query)).await.map_err(unanswered)?;
        serde_json::from_slice(&bytes)
            .map_err(|error| TransportError::Server { status: 200, message: unreadable(error) })
    }

    /// A request that changes something. It goes out once, and an error says whether it may have arrived.
    async fn change(&self, method: Method, path: &[&str], body: &impl Serialize) -> TransportResult<Vec<u8>> {
        answer(self.request(method, path, &[]).timeout(ANSWER_TIMEOUT).json(body)).await
    }

    async fn change_for<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &[&str],
        body: &impl Serialize,
    ) -> TransportResult<T> {
        // A success that cannot be read is a request that worked with its answer lost.
        serde_json::from_slice(&self.change(method, path, body).await?)
            .map_err(|error| TransportError::Network(unreadable(error)))
    }

    pub(super) fn contacts(&self) -> Arc<ContactIndex> {
        self.contacts.read().clone()
    }

    pub(super) async fn map_messages<'a>(
        &self,
        raws: impl IntoIterator<Item = &'a proto::Message, IntoIter: Clone>,
    ) -> Vec<Message> {
        let raws = raws.into_iter();
        let paths = self.attachments.resolve(raws.clone().flat_map(downloads).collect()).await;
        let contacts = self.contacts();
        raws.map(|raw| to_message(raw, &contacts, &paths)).collect()
    }

    pub(super) async fn map_message(&self, raw: &proto::Message) -> Message {
        self.map_messages([raw]).await.remove(0)
    }

    pub(super) async fn map_chats(self: &Arc<Self>, raws: &[proto::Chat]) -> Vec<Chat> {
        let paths = self
            .attachments
            .resolve(raws.iter().filter_map(|raw| raw.last_message.as_deref()).flat_map(downloads).collect())
            .await;
        let contacts = self.contacts();
        let mut chats = Vec::with_capacity(raws.len());
        let mut missing = Vec::new();
        for raw in raws {
            let icon = match &raw.photo {
                Some(photo) => {
                    let name = Pictures::name("chat", &raw.guid, photo);
                    let icon = self.pictures.find(&name).await;
                    if icon.is_none() && self.pictures.asked.lock().insert(name.clone()) {
                        missing.push((raw.guid.clone(), photo.clone(), name));
                    }
                    icon
                }
                None => None,
            };
            chats.push(to_chat(raw, icon, &contacts, &paths));
        }
        if !missing.is_empty() {
            tokio::spawn(self.clone().fetch_icons(missing));
        }
        chats
    }

    pub(super) async fn map_chat(self: &Arc<Self>, raw: &proto::Chat) -> Chat {
        self.map_chats(std::slice::from_ref(raw)).await.remove(0)
    }

    /// Beside whatever needs the chats: a slow photo must not hold up the list.
    async fn fetch_icons(self: Arc<Self>, missing: Vec<(String, String, String)>) {
        let fetch = |(chat_guid, photo, name): (String, String, String)| {
            let inner = self.clone();
            async move {
                if let Some(icon) =
                    inner.fetch_picture(&["attachments", &photo], &[("as", "web".to_owned())], &name).await
                {
                    inner.emit(TransportEvent::ChatIcon { chat_guid, icon });
                }
            }
        };
        futures_util::stream::iter(missing).for_each_concurrent(PICTURES, fetch).await;
    }

    async fn fetch_picture(&self, path: &[&str], query: &[(&str, String)], name: &str) -> Option<String> {
        match answer(self.request(Method::GET, path, query)).await {
            Ok(bytes) => self.pictures.put(name, bytes).await,
            Err(error) => {
                tracing::debug!("photo: {}", crate::private::scrub(error));
                self.pictures.asked.lock().remove(name);
                None
            }
        }
    }

    /// Reads the address book when it is another one than last time, and hands it on: first with the photos
    /// that are here, then with the ones that were missing. An empty one is a Mac that withdrew
    /// the permission, and takes no names away.
    pub(super) async fn refresh_contacts(self: &Arc<Self>) -> TransportResult<()> {
        let mut book = self.book.lock().await;
        let mut request = self.request(Method::GET, &["contacts"], &[]);
        if let Some(version) = &*book {
            request = request.header(header::IF_NONE_MATCH, version);
        }
        let response = request.send().await.map_err(lost).map_err(unanswered)?;
        let status = response.status();
        if status == StatusCode::NOT_MODIFIED {
            return Ok(());
        }
        let version = response.headers().get(header::ETAG).and_then(|tag| tag.to_str().ok()).map(str::to_owned);
        let bytes = response.bytes().await.map_err(|error| TransportError::Network(describe(error)))?;
        if !status.is_success() {
            return Err(refusal(status, &bytes));
        }
        let raw: Vec<proto::Contact> = serde_json::from_slice(&bytes)
            .map_err(|error| TransportError::Server { status: 200, message: unreadable(error) })?;
        *book = version;
        if raw.is_empty() && !self.contacts().is_empty() {
            tracing::warn!("Petrel: the Mac has no contacts, keeping the last ones");
            return Ok(());
        }
        let missing = self.show_contacts(&raw).await;
        if !missing.is_empty() {
            let inner = self.clone();
            tokio::spawn(async move {
                let fetch = |(id, name): (String, String)| {
                    let inner = inner.clone();
                    async move { inner.fetch_picture(&["contacts", &id, "photo"], &[], &name).await }
                };
                let photos = futures_util::stream::iter(missing).map(fetch).buffer_unordered(PICTURES);
                if photos.filter_map(std::future::ready).count().await > 0 {
                    // Held so that a newer list is not followed by this one.
                    let _reading = inner.book.lock().await;
                    inner.show_contacts(&raw).await;
                }
            });
        }
        Ok(())
    }

    /// Returns the photos to ask for, by contact and file name.
    async fn show_contacts(&self, raw: &[proto::Contact]) -> Vec<(String, String)> {
        let mut missing = Vec::new();
        let mut contacts = Vec::with_capacity(raw.len());
        for contact in raw {
            let mut avatar = None;
            if let Some(photo) = &contact.photo {
                let name = Pictures::name("contact", &contact.id, photo);
                avatar = self.pictures.find(&name).await;
                if avatar.is_none() && self.pictures.asked.lock().insert(name.clone()) {
                    missing.push((contact.id.clone(), name));
                }
            }
            contacts.push(to_contact(contact, avatar));
        }
        *self.contacts.write() = Arc::new(ContactIndex::new(&contacts));
        self.emit(TransportEvent::Contacts(contacts));
        missing
    }

    /// `send` as the answer of the call that made it.
    pub(super) async fn outcome(&self, send: proto::Send) -> TransportResult<Message> {
        match send.state {
            SendState::Sent { message } => Ok(Message { temp_guid: Some(send.id), ..self.map_message(&message).await }),
            SendState::Queued | SendState::Handed => Err(TransportError::Queued("The Mac is still sending it".into())),
            SendState::Failed { reached: proto::Reached::No, reason } => {
                Err(TransportError::Server { status: 502, message: reason })
            }
            SendState::Failed { reached: proto::Reached::Unknown, reason } => Err(TransportError::Unconfirmed(reason)),
        }
    }

    async fn send(&self, path: &[&str], body: &impl Serialize) -> TransportResult<Message> {
        self.outcome(self.change_for(Method::POST, path, body).await?).await
    }

    /// Asks for a send by its id. Where the server never heard of it, it is told to refuse it from now
    /// on, so that a request still on its way cannot make a liar of the answer.
    async fn send_outcome(&self, id: &str, epoch: Option<&str>, written: Millis) -> TransportResult<Message> {
        let nobody_said = |error: TransportError| TransportError::Network(error.to_string());
        let send = match self.read::<proto::Send>(&["sends", id], &[]).await {
            Err(TransportError::Server { status: 404, .. }) if now_ms() - written >= REMEMBERED => {
                return Err(TransportError::Network("The server may have forgotten this message by now".into()));
            }
            Err(TransportError::Server { status: 404, .. }) => {
                self.change_for(Method::DELETE, &["sends", id], &()).await
            }
            known => known,
        }
        .map_err(nobody_said)?;
        if matches!(send.state, proto::SendState::Failed { reached: proto::Reached::No, .. }) {
            // A journal that began after the send never saw it, and says so of every id once asked to
            // close it. Read last: a journal is never followed by an older one.
            let info: proto::Info = self.read(&["info"], &[]).await.map_err(nobody_said)?;
            if epoch != Some(info.epoch.as_str()) {
                return Err(TransportError::Network("The server has lost its record of this message".into()));
            }
        }
        self.outcome(send).await
    }

    /// `part` or the first one that `wanted` takes.
    async fn part_of(
        &self,
        message_guid: &str,
        part: Option<u32>,
        wanted: fn(&Part) -> Option<u32>,
    ) -> TransportResult<u32> {
        if let Some(part) = part {
            return Ok(part);
        }
        let message: proto::Message = self
            .read(&["messages", message_guid], &[])
            .await
            .map_err(|error| TransportError::Unsent(error.to_string()))?;
        Ok(message.parts.iter().find_map(wanted).unwrap_or(0))
    }

    fn end_stream(&self) -> bool {
        self.stream.lock().take().map(|stream| stream.abort()).is_some()
    }
}

#[async_trait]
impl AttachmentSource for Inner {
    async fn download(&self, guid: &str, original: bool, target: &Path, progress: &OnProgress) -> TransportResult<()> {
        let form = if original { "original" } else { "web" };
        let request =
            self.request(Method::GET, &["attachments", guid], &[("as", form.to_owned())]).timeout(TRANSFER_TIMEOUT);
        let response = request.send().await.map_err(lost).map_err(unanswered)?;
        let status = response.status();
        if !status.is_success() {
            return Err(refusal(status, &response.bytes().await.unwrap_or_default()));
        }
        stream_to(response, target, progress, |error| TransportError::Network(describe(error))).await
    }
}

/// The index of a part that has a bubble.
fn shown_part(part: &Part) -> Option<u32> {
    if let Part::Text { index, .. } | Part::Attachment { index, .. } = part { Some(*index) } else { None }
}

fn unavailable<T>(what: &str) -> TransportResult<T> {
    Err(TransportError::Unsent(format!("Petrel cannot {what}")))
}

fn new_id() -> String {
    format!("{:016x}{:016x}", fastrand::u64(..), fastrand::u64(..))
}

/// The server makes a path on the Mac of it, and refuses a name that cannot be one.
fn file_name(name: &str) -> String {
    let mut safe: String =
        name.chars().map(|c| if matches!(c, '/' | '\\' | ':') || c.is_control() { '-' } else { c }).collect();
    if safe.starts_with('.') {
        safe.replace_range(..1, "_");
    }
    if safe.len() <= FILE_NAME {
        return safe;
    }
    let end = safe.rfind('.').filter(|dot| safe.len() - dot <= 20).map_or(String::new(), |dot| safe.split_off(dot));
    safe.truncate(safe.floor_char_boundary(FILE_NAME - end.len()));
    safe + &end
}

/// Every connection is checked against the pinned certificate, so one can be used again. The
/// server knows a send by its id, so a lost answer is asked about and not guessed at.
pub struct PetrelTransport {
    inner: Arc<Inner>,
}

impl PetrelTransport {
    pub fn new(options: PetrelOptions) -> reqwest::Result<Self> {
        let pictures = Pictures {
            dir: avatars_beside(&options.attachments_dir),
            here: tokio::sync::OnceCell::new(),
            asked: Mutex::default(),
        };
        Ok(Self {
            inner: Arc::new(Inner {
                http: options.server.http()?,
                server: options.server,
                attachments: AttachmentCache::new(options.attachments_dir),
                contacts: RwLock::default(),
                book: tokio::sync::Mutex::default(),
                pictures,
                listeners: Mutex::default(),
                reached: Mutex::default(),
                stream: Mutex::default(),
            }),
        })
    }
}

impl Drop for PetrelTransport {
    fn drop(&mut self) {
        self.inner.end_stream();
    }
}

#[async_trait]
impl Transport for PetrelTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Petrel
    }

    fn table(&self) -> Option<&dyn MessageTable> {
        None
    }

    fn certificate(&self) -> Option<&str> {
        Some(self.inner.server.certificate())
    }

    fn resume_from(&self, point: StreamPoint) {
        *self.inner.reached.lock() = Some(point);
    }

    async fn connect(&self) -> TransportResult<ServerInfo> {
        let inner = &self.inner;
        inner.end_stream();
        inner.emit(TransportEvent::Connection { status: ConnectionStatus::Connecting, error: None });
        let nameless = inner.contacts().is_empty();
        // Beside the rest where there are names already.
        let names = async {
            if nameless && let Err(error) = inner.refresh_contacts().await {
                tracing::warn!("contacts: {}", crate::private::scrub(error));
            }
        };
        let (opened, ()) = tokio::join!(inner.open(), names);
        match opened {
            Ok(opened) => {
                let info = opened.info.clone();
                let task = tokio::spawn(super::stream::run(Arc::downgrade(inner), opened)).abort_handle();
                *inner.stream.lock() = Some(task);
                Ok(info)
            }
            Err(error) => {
                inner.emit(TransportEvent::Connection {
                    status: ConnectionStatus::Offline,
                    error: Some(error.to_string()),
                });
                Err(error)
            }
        }
    }

    async fn disconnect(&self) {
        if self.inner.end_stream() {
            self.inner.emit(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None });
        }
    }

    async fn server_info(&self) -> TransportResult<ServerInfo> {
        self.inner.read::<proto::Info>(&["info"], &[]).await.map(|info| to_server_info(&info))
    }

    fn subscribe(&self) -> mpsc::UnboundedReceiver<TransportEvent> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.inner.listeners.lock().push(sender);
        receiver
    }

    fn seed_contacts(&self, contacts: &[Contact]) {
        if !contacts.is_empty() {
            *self.inner.contacts.write() = Arc::new(ContactIndex::new(contacts));
        }
    }

    /// All of them, on one page.
    async fn list_chats(&self, options: ListChatsOptions) -> TransportResult<Page<Chat>> {
        if options.offset.unwrap_or(0) > 0 {
            return Ok(Page { items: Vec::new(), has_more: false });
        }
        let sync: proto::Sync = self.inner.read(&["sync"], &[]).await?;
        Ok(Page { items: self.inner.map_chats(&sync.chats).await, has_more: false })
    }

    async fn get_chat(&self, chat_guid: &str) -> TransportResult<Chat> {
        let chat: proto::Chat = self.inner.read(&["chats", chat_guid], &[]).await?;
        Ok(self.inner.map_chat(&chat).await)
    }

    async fn load_messages(&self, chat_guid: &str, options: LoadMessagesOptions) -> TransportResult<Page<Message>> {
        let (skip, wanted) = (options.offset as usize, options.offset + options.limit);
        // The last place there can be in that millisecond.
        let mut before = options.before.map(|date| Position { date, row: i64::MAX });
        let mut found: Vec<proto::Message> = Vec::new();
        let mut has_more = true;
        while has_more && found.len() < wanted as usize {
            let mut query = vec![("limit", (wanted - found.len() as u32).min(SERVER_PAGE).to_string())];
            query.extend(before.map(|before| ("before", before.to_string())));
            let page: proto::Page = self.inner.read(&["chats", chat_guid, "messages"], &query).await?;
            has_more = page.more && !page.messages.is_empty();
            before = page.messages.last().map(proto::Message::position);
            found.extend(page.messages);
        }
        found.drain(..skip.min(found.len()));
        found.reverse();
        Ok(Page { items: self.inner.map_messages(&found).await, has_more })
    }

    async fn messages_by_guid(&self, guids: &[String]) -> TransportResult<Vec<Message>> {
        let mut found: Vec<proto::Message> = Vec::new();
        for guids in guids.chunks(SERVER_LIST) {
            found.extend(self.inner.read::<Vec<proto::Message>>(&["messages"], &[("guids", guids.join(","))]).await?);
        }
        Ok(self.inner.map_messages(&found).await)
    }

    async fn search_messages(&self, query: &str, filters: &SearchFilters) -> TransportResult<Vec<Message>> {
        let limit = filters.limit.unwrap_or(50);
        let has = match filters.attachments {
            Some(AttachmentFilter::Image) => Some("image"),
            Some(AttachmentFilter::Video) => Some("video"),
            Some(AttachmentFilter::File) => Some("file"),
            None => filters.links.then_some("link"),
        };
        let from: Vec<&str> =
            filters.senders.iter().map(String::as_str).chain(filters.from_me.then_some("me")).collect();
        let mut asked = vec![("q", query.to_owned()), ("limit", limit.to_string())];
        asked.extend(has.map(|has| ("has", has.to_owned())));
        asked.extend((!from.is_empty()).then(|| ("from", from.join(","))));
        asked.extend(filters.after.map(|after| ("since", after.to_string())));
        asked.extend(filters.before.map(|before| ("until", before.to_string())));
        let chats = match (&filters.chat_guid, &filters.chat_guids) {
            (Some(one), Some(some)) if !some.contains(one) => return Ok(Vec::new()),
            (Some(one), _) => Some(vec![one.clone()]),
            (None, some) => some.clone(),
        };
        let mut found: Vec<proto::Message> = Vec::new();
        match chats {
            None => found = self.inner.read::<proto::Page>(&["search"], &asked).await?.messages,
            Some(chats) => {
                for chats in chats.chunks(SERVER_LIST) {
                    let asked: Vec<_> = asked.iter().cloned().chain([("chat", chats.join(","))]).collect();
                    found.extend(self.inner.read::<proto::Page>(&["search"], &asked).await?.messages);
                }
                found.sort_by_key(|message| std::cmp::Reverse(message.position()));
                found.truncate(limit as usize);
            }
        }
        if filters.links {
            found.retain(|message| message.link.is_some());
        }
        Ok(self.inner.map_messages(&found).await)
    }

    async fn list_contacts(&self) -> TransportResult<Vec<Contact>> {
        let raw: Vec<proto::Contact> = self.inner.read(&["contacts"], &[]).await?;
        Ok(raw.iter().map(|contact| to_contact(contact, None)).collect())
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
        if options.effect.is_some() {
            return unavailable("send a message with an effect");
        }
        let reply_to = match options.reply_to {
            Some(message) => {
                let part = self.inner.part_of(&message, None, shown_part).await?;
                Some(proto::PartRef { message, part })
            }
            None => None,
        };
        let body = proto::NewMessage {
            id: options.temp_guid.unwrap_or_else(new_id),
            text: Some(text.to_owned()),
            reply_to,
            ..Default::default()
        };
        self.inner.send(&["chats", chat_guid, "messages"], &body).await
    }

    async fn prepare_attachment(&self, path: &Path) -> TransportResult<Upload> {
        let fitted = crate::gif::fit_for_send(path, self.inner.attachments.dir()).await;
        Upload::read(&fitted).await.map_err(|error| TransportError::Unsent(error.to_string()))
    }

    async fn send_attachment(
        &self,
        _: Cleared,
        chat_guid: &str,
        upload: Upload,
        options: SendAttachmentOptions,
    ) -> TransportResult<Message> {
        let id = options.temp_guid.unwrap_or_else(new_id);
        let name = options.name.or_else(|| Some(upload.path.file_name()?.to_string_lossy().into_owned()));
        // The file alone sends nothing.
        answer(self.inner.request(Method::PUT, &["uploads", &id], &[]).timeout(UPLOAD_TIMEOUT).body(upload.bytes))
            .await
            .map_err(|error| TransportError::Unsent(error.to_string()))?;
        let body = proto::NewMessage {
            id: id.clone(),
            upload: Some(id),
            name: name.as_deref().map(file_name),
            ..Default::default()
        };
        self.inner.send(&["chats", chat_guid, "messages"], &body).await
    }

    async fn send_outcome(&self, temp_guid: &str, epoch: Option<&str>, written: Millis) -> TransportResult<Message> {
        self.inner.send_outcome(temp_guid, epoch, written).await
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
        _service: Option<Service>,
    ) -> TransportResult<Chat> {
        let (id, written) = (new_id(), now_ms());
        let epoch = self.inner.reached.lock().as_ref().map(|point| point.epoch.clone());
        let body = proto::NewChat { id: id.clone(), addresses: addresses.to_vec(), text: first_message.to_owned() };
        let mut sent = self.inner.send(&["chats"], &body).await;
        let end = tokio::time::Instant::now() + SEND_TEXT_TIMEOUT;
        while matches!(sent, Err(TransportError::Queued(_) | TransportError::Network(_)))
            && tokio::time::Instant::now() < end
        {
            tokio::time::sleep(ASK_AGAIN).await;
            sent = self.inner.send_outcome(&id, epoch.as_deref(), written).await;
        }
        let sent = sent?;
        self.get_chat(&sent.chat_guid).await.map_err(|error| TransportError::Network(error.to_string()))
    }

    async fn mark_read(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
        self.inner.change(Method::POST, &["chats", chat_guid, "read"], &proto::MarkRead { read: true }).await.map(drop)
    }

    async fn delete_chat(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
        self.inner.change(Method::DELETE, &["chats", chat_guid], &()).await.map(drop)
    }

    async fn schedule_text(
        &self,
        _: Cleared,
        chat_guid: &str,
        text: &str,
        send_at: Millis,
    ) -> TransportResult<ScheduledMessage> {
        let entry = proto::Scheduled { id: new_id(), chat: chat_guid.to_owned(), text: text.to_owned(), at: send_at };
        self.inner.change_for(Method::POST, &["scheduled"], &entry).await.map(to_scheduled)
    }

    async fn list_scheduled(&self) -> TransportResult<Vec<ScheduledMessage>> {
        let entries: Vec<proto::Scheduled> = self.inner.read(&["scheduled"], &[]).await?;
        Ok(entries.into_iter().map(to_scheduled).collect())
    }

    async fn cancel_scheduled(&self, _: Cleared, id: &str) -> TransportResult<()> {
        self.inner.change(Method::DELETE, &["scheduled", id], &()).await.map(drop)
    }

    async fn react(
        &self,
        _: Cleared,
        _chat_guid: &str,
        message_guid: &str,
        kind: TapbackKind,
        options: ReactOptions,
    ) -> TransportResult<()> {
        let emoji = options.emoji.filter(|_| kind == TapbackKind::Emoji);
        let part = self.inner.part_of(message_guid, options.part_index, shown_part).await?;
        let body = proto::React { kind: from_kind(kind), emoji, part, on: !options.remove };
        self.inner.change(Method::POST, &["messages", message_guid, "reaction"], &body).await.map(drop)
    }

    async fn set_typing(&self, chat_guid: &str, typing: bool) -> TransportResult<()> {
        self.inner.change(Method::POST, &["chats", chat_guid, "typing"], &proto::Typing { typing }).await.map(drop)
    }

    async fn mark_unread(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
        self.inner.change(Method::POST, &["chats", chat_guid, "read"], &proto::MarkRead { read: false }).await.map(drop)
    }

    async fn edit_message(
        &self,
        _: Cleared,
        _chat_guid: &str,
        message_guid: &str,
        text: &str,
        options: EditOptions,
    ) -> TransportResult<Message> {
        let text_part = |part: &Part| if let Part::Text { index, .. } = part { Some(*index) } else { None };
        let part = self.inner.part_of(message_guid, options.part_index, text_part).await?;
        let edited: proto::Message = self
            .inner
            .change_for(Method::POST, &["messages", message_guid, "edit"], &proto::Edit { part, text: text.to_owned() })
            .await?;
        Ok(self.inner.map_message(&edited).await)
    }

    /// The server takes one part back at a time.
    async fn unsend_message(
        &self,
        _: Cleared,
        _chat_guid: &str,
        message_guid: &str,
        part_index: Option<u32>,
    ) -> TransportResult<()> {
        let mut part = self.inner.part_of(message_guid, part_index, shown_part).await?;
        loop {
            let left: proto::Message = self
                .inner
                .change_for(Method::POST, &["messages", message_guid, "unsend"], &proto::Unsend { part })
                .await?;
            match left.parts.iter().filter_map(shown_part).find(|next| *next != part) {
                Some(next) if part_index.is_none() => part = next,
                _ => return Ok(()),
            }
        }
    }

    async fn rename_group(&self, _: Cleared, chat_guid: &str, name: &str) -> TransportResult<()> {
        self.inner
            .change(Method::PUT, &["chats", chat_guid, "name"], &proto::Rename { name: name.to_owned() })
            .await
            .map(drop)
    }

    async fn add_participant(&self, _: Cleared, chat_guid: &str, address: &str) -> TransportResult<()> {
        self.inner
            .change(Method::POST, &["chats", chat_guid, "members"], &proto::Member { address: address.to_owned() })
            .await
            .map(drop)
    }

    async fn remove_participant(&self, _: Cleared, chat_guid: &str, address: &str) -> TransportResult<()> {
        self.inner.change(Method::DELETE, &["chats", chat_guid, "members", address], &()).await.map(drop)
    }

    async fn leave_group(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
        self.inner.change(Method::POST, &["chats", chat_guid, "leave"], &()).await.map(drop)
    }

    async fn set_group_icon(&self, _: Cleared, _chat_guid: &str, _path: &Path) -> TransportResult<()> {
        unavailable("change the photo of a group")
    }

    async fn locations(&self) -> TransportResult<Option<Vec<FriendLocation>>> {
        Ok(to_friends(&self.inner.read(&["locations"], &[]).await?))
    }

    async fn map_snapshot(&self, request: &MapSnapshotRequest) -> TransportResult<Vec<u8>> {
        let (latitude, longitude) = request.rounded();
        let query = [
            ("latitude", latitude.to_string()),
            ("longitude", longitude.to_string()),
            ("width", request.width.to_string()),
            ("height", request.height.to_string()),
            ("scale", request.scale.to_string()),
            ("dark", request.dark.to_string()),
            ("span", request.span.to_string()),
        ];
        answer(self.inner.request(Method::GET, &["map"], &query)).await.map_err(unanswered)
    }

    async fn focus_status(&self, _address: &str) -> TransportResult<FocusStatus> {
        Ok(FocusStatus::Unknown)
    }

    async fn notify_silenced(&self, _: Cleared, _chat_guid: &str, message_guid: &str) -> TransportResult<()> {
        self.inner.change(Method::POST, &["messages", message_guid, "notify"], &()).await.map(drop)
    }

    async fn create_facetime_link(&self, _: Cleared) -> TransportResult<String> {
        unavailable("start a FaceTime call")
    }

    async fn answer_facetime(&self, _: Cleared, _call_uuid: &str) -> TransportResult<String> {
        unavailable("answer a FaceTime call")
    }

    async fn leave_facetime(&self, _: Cleared, _call_uuid: &str) -> TransportResult<()> {
        unavailable("end a FaceTime call")
    }
}
