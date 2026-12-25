//! The only way from here to the BlueBubbles server, and in `petrel.rs` to a Petrel. Every
//! request goes through `ask`, which takes a `Route`: a closed list of the routes that only look
//! something up. There is no function that takes a path or a method, so a request that changes
//! something cannot be written without adding it to this list, and `tests/stdio.rs` compares the
//! list with the one it allows. The core's transports are not used for the same reason, and
//! because they save photos into the app's cache.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use messages_core::bluebubbles::client::build_search_where;
use messages_core::bluebubbles::map::{
    MapOptions, RawChat, RawContact, RawMessage, parse_json, to_chat, to_contact, to_message,
};
use messages_core::config::ServerConfig;
use messages_core::contacts::{AddressMap, ContactIndex};
use messages_core::conversations::{Grouping, conversation_guid, conversation_members, group_chats};
use messages_core::petrel::is_petrel;
use messages_core::transport::SearchFilters;
use messages_core::{Chat, Contact, Message, Millis};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::petrel::Petrel;

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Names are a nicety: a code is not held up for the address book.
const CONTACTS_TIMEOUT: Duration = Duration::from_secs(4);
const CONTACTS_TTL: Duration = Duration::from_secs(10 * 60);
const CONTACTS_RETRY: Duration = Duration::from_secs(30);
const CHAT_LIMIT: u32 = 1000;
const PAGE: u32 = 100;
/// How far `messages` reads on when most of a page is tapbacks.
const PAGES: u32 = 10;
/// The most the server gives in one answer.
const MESSAGE_LIMIT: u32 = 1000;
/// How many row numbers a wait reads on from its cursor. Numbers can be missing by the thousands,
/// so without a limit a few messages could take more requests than a wait has time for.
pub(crate) const MAX_SPAN: i64 = 5000;
pub const TOO_FAR: &str = "That `cursor` is too far back: the last message is more than 5000 row numbers past it. Call `now` again, and have the service send a new code after that.";

macro_rules! routes {
    ($($name:ident: $method:ident $path:literal,)+) => {
        #[derive(Clone, Copy)]
        enum Route {
            $($name),+
        }

        impl Route {
            fn parts(self) -> (reqwest::Method, &'static str) {
                match self {
                    $(Route::$name => (reqwest::Method::$method, $path)),+
                }
            }
        }

        /// Every route there is, for the test that holds them to an allowlist.
        pub const ROUTES: &[(&str, &str)] = &[$((stringify!($method), $path)),+];
    };
}

// BlueBubbles lists chats and messages by POST only: the filters go in a body.
routes! {
    Contacts: GET "/api/v1/contact",
    Chats: POST "/api/v1/chat/query",
    Messages: POST "/api/v1/message/query",
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: Option<T>,
    #[serde(default)]
    encrypted: Option<bool>,
    #[serde(default)]
    metadata: Value,
}

struct Reply<T> {
    data: T,
    /// What time the server had.
    time: Option<Millis>,
    /// How many there are of what `data` lists, when the server says.
    total: Option<u64>,
}

#[derive(Default)]
struct Book {
    cards: Arc<Cards>,
    /// Whether the last request for them got all of them.
    whole: bool,
    next_read: Option<Instant>,
}

/// What the address book has on an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Card {
    Named(String),
    /// The address book was read in full, and has it on no card.
    None,
    /// The address book was not read in full, or has it on a card that does not say whose it is,
    /// or it is no address.
    Unresolved,
}

/// The address book, made ready once for all that is looked up in it.
#[derive(Default)]
pub struct Cards {
    names: ContactIndex,
    /// Every address there is a card for. `names` leaves out a card without a name, and an
    /// address that fits two people.
    known: AddressMap<()>,
}

impl Cards {
    fn new(contacts: &[Contact]) -> Self {
        let mut known = AddressMap::default();
        contacts.iter().flat_map(|contact| &contact.addresses).for_each(|address| known.insert(address, ()));
        Self { names: ContactIndex::new(contacts), known }
    }

    /// Whose card `address` is on.
    pub fn find(&self, address: &str) -> Card {
        match self.names.resolve(address) {
            Some(name) => Card::Named(name.to_owned()),
            None if usable(address) && self.known.get(address).is_none() => Card::None,
            None => Card::Unresolved,
        }
    }
}

/// Whether there is anything in `address` to compare: an alphanumeric sender has letters.
pub(crate) fn usable(address: &str) -> bool {
    address.chars().any(|c| c.is_alphabetic() || c.is_ascii_digit())
}

/// Whether `raw` has the shape in which the server gives a card. It always sends both lists, and
/// only entries with an address.
fn is_card(raw: &Value) -> bool {
    ["phoneNumbers", "emails"].iter().all(|list| {
        raw[*list]
            .as_array()
            .is_some_and(|entries| entries.iter().all(|entry| entry["address"].as_str().is_some_and(usable)))
    })
}

/// Whether a sender that is on none of `contacts` is nobody the owner knows. A list that is empty
/// is what a Mac gives that may not read its address book.
fn is_whole(reply: &Reply<Vec<Value>>, contacts: &[Contact]) -> bool {
    reply.data.iter().all(is_card)
        && reply.total.is_none_or(|total| total <= reply.data.len() as u64)
        && names_somebody(contacts)
}

pub(crate) fn names_somebody(contacts: &[Contact]) -> bool {
    contacts.iter().any(|contact| !contact.name.trim().is_empty() && !contact.addresses.is_empty())
}

/// A place in the order in which the Mac got its messages, and what time the Mac had there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    /// chat.db numbers its rows as they come in, and uses no number twice.
    pub row: i64,
    /// Says nothing about which messages are new. None when the server gave no date.
    pub time: Option<Millis>,
}

impl std::fmt::Display for Cursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "c{}.{}", self.row, self.time.unwrap_or(0))
    }
}

impl std::str::FromStr for Cursor {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let parts = text.trim().strip_prefix('c').and_then(|rest| rest.split_once('.'));
        let number = |part: &str| part.parse::<i64>().ok().filter(|number| *number >= 0);
        parts
            .and_then(|(row, time)| {
                Some(Cursor { row: number(row)?, time: Some(number(time)?).filter(|time| *time > 0) })
            })
            .ok_or_else(|| "`cursor` has to be one that `now` or wait_for_code gave.".into())
    }
}

/// A message as it was first sent.
pub struct Received {
    pub message: Message,
    /// Its text before the core took characters out of it.
    pub written: String,
}

/// What the Mac got after a cursor.
pub struct Arrived {
    /// The last to arrive first.
    pub messages: Vec<Received>,
    /// The last row there was, whatever it was.
    pub end: Cursor,
}

pub struct Reader {
    server: Server,
    book: tokio::sync::Mutex<Book>,
}

enum Server {
    BlueBubbles(BlueBubbles),
    Petrel(Petrel),
}

struct BlueBubbles {
    http: reqwest::Client,
    base: reqwest::Url,
    password: String,
}

/// The chats, with one person's several chats folded together as in the app's sidebar.
pub struct Chats {
    pub all: Vec<Arc<Chat>>,
    grouping: Grouping,
    names: ContactIndex,
}

impl Chats {
    pub fn conversations(&self) -> impl Iterator<Item = &Chat> {
        self.all.iter().map(Arc::as_ref).filter(|chat| conversation_guid(&self.grouping, &chat.guid) == chat.guid)
    }

    pub fn members(&self, guid: &str) -> Vec<String> {
        conversation_members(&self.grouping, guid)
    }

    pub fn find(&self, guid: &str) -> Option<&Chat> {
        let primary = conversation_guid(&self.grouping, guid);
        self.all.iter().map(Arc::as_ref).find(|chat| chat.guid == primary)
    }

    pub fn name(&self, messages: Vec<Message>) -> Vec<Message> {
        name(messages, &self.names)
    }
}

/// A message without the names of its people.
fn plain(raw: &RawMessage) -> Message {
    to_message(raw, None, &MapOptions::default())
}

/// Not a tapback, a sticker, an edit, an unsent message or something that happened to a group.
/// Those can repeat the text of an older message under a date of their own.
fn original(raw: &RawMessage) -> bool {
    let empty = |field: &Option<String>| field.as_deref().is_none_or(|field| matches!(field, "" | "0"));
    raw.item_type == 0
        && empty(&raw.associated_message_guid)
        && empty(&raw.associated_message_type)
        && raw.date_edited.is_none()
        && raw.date_retracted.is_none()
}

/// The last of `rows`, or `row` when that is later. The core takes a row without a number for row
/// 0, and a cursor made of that would stand still or go past messages nobody saw.
fn last(rows: &[RawMessage], row: i64) -> Result<i64, String> {
    if rows.iter().any(|row| row.original_rowid <= 0) {
        return Err(
            "The Messages server gave a message without its row number, so there is no telling which messages are new."
                .into(),
        );
    }
    Ok(rows.iter().map(|row| row.original_rowid).max().unwrap_or(row).max(row))
}

fn received(rows: &[RawMessage]) -> Vec<Received> {
    rows.iter()
        .filter(|row| original(row))
        .map(|row| Received { message: plain(row), written: row.text.clone().unwrap_or_default() })
        .collect()
}

fn name(messages: Vec<Message>, names: &ContactIndex) -> Vec<Message> {
    messages.into_iter().map(|message| names.relabel_message(&message).unwrap_or(message)).collect()
}

impl BlueBubbles {
    fn new(server: ServerConfig) -> Result<Self, String> {
        let typed = server.url.trim();
        let base = reqwest::Url::parse(typed)
            .ok()
            .filter(|url| url.has_host() && matches!(url.scheme(), "http" | "https"))
            .or_else(|| reqwest::Url::parse(&format!("http://{typed}")).ok().filter(reqwest::Url::has_host))
            .ok_or("The server address is not a URL.")?;
        // A redirect would hand the password to whoever it points at.
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self { http, base, password: server.password })
    }

    async fn ask<T: DeserializeOwned>(&self, route: Route, filters: Option<Value>) -> Result<T, String> {
        self.ask_at(route, filters).await.map(|reply| reply.data)
    }

    async fn ask_at<T: DeserializeOwned>(&self, route: Route, filters: Option<Value>) -> Result<Reply<T>, String> {
        // reqwest puts the URL, and so the password, in its errors.
        let plain = |error: reqwest::Error| {
            let error = error.without_url();
            let cause = std::iter::successors(std::error::Error::source(&error), |error| error.source()).last();
            format!(
                "The Messages server cannot be reached: {}",
                cause.map_or_else(|| error.to_string(), ToString::to_string)
            )
        };
        let (method, path) = route.parts();
        let mut url = self.base.clone();
        url.set_path(path);
        let mut request = self.http.request(method, url).query(&[("password", &self.password)]);
        if let Some(filters) = filters {
            request = request.json(&filters);
        }
        let response = request.send().await.map_err(plain)?;
        let date = response
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|date| chrono::DateTime::parse_from_rfc2822(date.to_str().ok()?).ok());
        let status = response.status();
        let body = response.bytes().await.map_err(plain)?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err("The Messages server refused the password.".into());
        }
        // Any other success, like 206, is not the whole answer.
        if status != reqwest::StatusCode::OK {
            return Err(format!("The Messages server answered with status {}.", status.as_u16()));
        }
        let envelope: Envelope<T> =
            parse_json(&body).map_err(|_| "The Messages server sent something unreadable.".to_owned())?;
        if envelope.encrypted == Some(true) {
            return Err("Turn off \"Encrypt communications\" in the BlueBubbles server settings.".into());
        }
        let total = ["total", "count"].iter().filter_map(|name| envelope.metadata[*name].as_u64()).max();
        envelope
            .data
            .map(|data| Reply { data, time: date.map(|date| date.timestamp_millis()), total })
            .ok_or_else(|| "The Messages server sent no data.".into())
    }

    /// The address book, and whether that is all of it.
    async fn contacts(&self) -> Result<(Vec<Contact>, bool), String> {
        let reply = self.ask_at::<Vec<Value>>(Route::Contacts, None).await?;
        let contacts: Vec<Contact> = reply
            .data
            .iter()
            .filter_map(|raw| RawContact::deserialize(raw).ok())
            .map(|raw| to_contact(&raw, None))
            .collect();
        let whole = is_whole(&reply, &contacts);
        Ok((contacts, whole))
    }

    async fn chats(&self) -> Result<Vec<Chat>, String> {
        let filters =
            json!({ "with": ["participants", "lastmessage"], "sort": "lastmessage", "limit": CHAT_LIMIT, "offset": 0 });
        let raw: Vec<RawChat> = self.ask(Route::Chats, Some(filters)).await?;
        Ok(raw.iter().map(|raw| to_chat(raw, &MapOptions::default())).collect())
    }

    /// One request, by date with the newest first, and what time the server had.
    async fn page(
        &self,
        mut filters: Value,
        limit: u32,
        offset: usize,
    ) -> Result<(Vec<RawMessage>, Option<Millis>), String> {
        filters["sort"] = json!("DESC");
        filters["limit"] = json!(limit);
        filters["offset"] = json!(offset);
        self.ask_at(Route::Messages, Some(filters)).await.map(|reply| (reply.data, reply.time))
    }

    async fn since(&self, after: Millis) -> Result<Vec<Received>, String> {
        let mut rows: Vec<RawMessage> = Vec::new();
        loop {
            let (page, _) = self.page(json!({ "after": after }), MESSAGE_LIMIT, rows.len()).await?;
            let last = page.len() < MESSAGE_LIMIT as usize;
            rows.extend(page);
            if last {
                break;
            }
        }
        // One that arrives between two pages moves the rest down, so the next page repeats a row.
        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert(row.guid.clone()));
        Ok(received(&rows))
    }

    /// The rows after `row`, at most a full answer of them, and what time the server had. Asks for
    /// no chats: a row that is not in one yet would be left out, and turn up later before a cursor
    /// that is already past it.
    async fn after(&self, row: i64) -> Result<(Vec<RawMessage>, Option<Millis>), String> {
        self.page(
            json!({ "where": [{ "statement": "message.ROWID > :row", "args": { "row": row } }] }),
            MESSAGE_LIMIT,
            0,
        )
        .await
    }

    /// An answer that is not full is all there is at one moment. The server only sorts by date,
    /// and rows that come in between two pages of that can push one across the edge unseen. So
    /// more than one answer is read by row number, in ranges that fit in one.
    async fn beyond(&self, row: i64) -> Result<Arrived, String> {
        let full = |rows: &[RawMessage]| rows.len() >= MESSAGE_LIMIT as usize;
        let near = |end: i64| if end - row > MAX_SPAN { Err(TOO_FAR.to_owned()) } else { Ok(end) };
        let (mut rows, time) = self.after(row).await?;
        let mut end = near(last(&rows, row)?)?;
        if full(&rows) {
            loop {
                let (newer, _) = self.after(end).await?;
                end = near(last(&newer, end)?)?;
                if !full(&newer) {
                    break;
                }
            }
            rows.clear();
            let mut from = row;
            while from < end {
                let through = end.min(from + i64::from(MESSAGE_LIMIT));
                let range = json!({ "statement": "message.ROWID > :row AND message.ROWID <= :through", "args": { "row": from, "through": through } });
                let (page, _) = self.page(json!({ "where": [range] }), MESSAGE_LIMIT, 0).await?;
                last(&page, from)?;
                rows.extend(page);
                from = through;
            }
        }
        rows.sort_by_key(|row| std::cmp::Reverse(row.original_rowid));
        Ok(Arrived { messages: received(&rows), end: Cursor { row: end, time } })
    }

    /// The server cannot be asked for its last row, so this takes the last of the newest messages
    /// by date, and then whatever came in after that one with an older date.
    async fn head(&self) -> Result<Cursor, String> {
        let (rows, time) = self.page(json!({}), PAGE, 0).await?;
        let mut row = last(&rows, 0)?;
        loop {
            let end = last(&self.after(row).await?.0, row)?;
            if end == row {
                return Ok(Cursor { row, time });
            }
            row = end;
        }
    }

    /// A tapback is a row of its own on the server.
    async fn messages(
        &self,
        text: Option<&str>,
        chats: Option<Vec<String>>,
        limit: usize,
    ) -> Result<Vec<Message>, String> {
        let chosen = SearchFilters { chat_guids: chats, ..SearchFilters::default() };
        let mut clauses: Vec<Value> = build_search_where(&chosen)
            .into_iter()
            .map(|clause| json!({ "statement": clause.statement, "args": clause.args.unwrap_or_else(|| json!({})) }))
            .collect();
        if let Some(text) = text {
            clauses.push(json!({ "statement": "message.text LIKE :text COLLATE NOCASE", "args": { "text": format!("%{text}%") } }));
        }
        let mut filters = json!({ "with": ["chats", "attachments"] });
        if !clauses.is_empty() {
            filters["where"] = Value::Array(clauses);
        }
        let mut found = Vec::new();
        for page in 0..PAGES {
            let (rows, _) = self.page(filters.clone(), PAGE, (page * PAGE) as usize).await?;
            let last = rows.len() < PAGE as usize;
            // `%` and `_` in the text are wildcards to the server.
            let said =
                |message: &Message| text.is_none_or(|text| message.text.to_lowercase().contains(&text.to_lowercase()));
            found.extend(
                rows.iter()
                    .map(plain)
                    .filter(|message| message.reaction.is_none() && message.group_event.is_none() && said(message)),
            );
            if last || found.len() >= limit {
                break;
            }
        }
        found.truncate(limit);
        Ok(found)
    }
}

/// The same question to whichever server it is.
macro_rules! ask {
    ($reader:ident, $what:ident($($with:expr),*)) => {
        match &$reader.server {
            Server::BlueBubbles(server) => server.$what($($with),*).await,
            Server::Petrel(server) => server.$what($($with),*).await,
        }
    };
}

impl Reader {
    pub fn new(server: ServerConfig) -> Result<Self, String> {
        let server = if is_petrel(&server.url) {
            Server::Petrel(Petrel::new(&server)?)
        } else {
            Server::BlueBubbles(BlueBubbles::new(server)?)
        };
        Ok(Self { server, book: tokio::sync::Mutex::default() })
    }

    /// The address book and whether it was read in full. When it was not, it is the last one that
    /// was, which will do to show names.
    async fn contacts(&self) -> (Arc<Cards>, bool) {
        let mut book = self.book.lock().await;
        if book.next_read.is_none_or(|next| Instant::now() >= next) {
            let answer = tokio::time::timeout(CONTACTS_TIMEOUT, async { ask!(self, contacts()) }).await;
            book.whole = false;
            if let Ok(Ok((contacts, whole))) = answer {
                book.whole = whole;
                if book.whole || book.cards.known.is_empty() {
                    book.cards = Arc::new(Cards::new(&contacts));
                }
            }
            book.next_read = Some(Instant::now() + if book.whole { CONTACTS_TTL } else { CONTACTS_RETRY });
        }
        (book.cards.clone(), book.whole)
    }

    pub async fn chats(&self) -> Result<Chats, String> {
        let (all, (cards, _)) = tokio::join!(async { ask!(self, chats()) }, self.contacts());
        let mut all = all?;
        let index = cards.names.among(&all);
        for chat in &mut all {
            if let Some(named) = index.relabel_chat(chat) {
                *chat = named;
            }
        }
        all.sort_by_key(|chat| std::cmp::Reverse(chat.last_activity));
        let all: Vec<Arc<Chat>> = all.into_iter().map(Arc::new).collect();
        let grouping = group_chats(&all, &index);
        Ok(Chats { all, grouping, names: index })
    }

    /// Every message as it was first sent, dated from `after` on, newest first.
    pub async fn since(&self, after: Millis) -> Result<Vec<Received>, String> {
        ask!(self, since(after))
    }

    /// What the Mac got after `row`, up to the last row there was at the start. What comes in
    /// later is after `end`. `TOO_FAR` when that is more than `MAX_SPAN` numbers.
    pub async fn beyond(&self, row: i64) -> Result<Arrived, String> {
        ask!(self, beyond(row))
    }

    /// The last row there is.
    pub async fn head(&self) -> Result<Cursor, String> {
        ask!(self, head())
    }

    /// The newest `limit` messages that say something.
    pub async fn messages(
        &self,
        text: Option<&str>,
        chats: Option<Vec<String>>,
        limit: usize,
    ) -> Result<Vec<Message>, String> {
        ask!(self, messages(text, chats, limit))
    }

    /// The address book, to look senders up in. None when it was not read in full just now or in
    /// the last minutes.
    pub async fn cards(&self) -> Option<Arc<Cards>> {
        let (cards, whole) = self.contacts().await;
        whole.then_some(cards)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_reads_back() {
        for cursor in [Cursor { row: 48213, time: Some(1_790_000_000_000) }, Cursor { row: 0, time: None }] {
            assert_eq!(cursor.to_string().parse(), Ok(cursor));
        }
        for text in ["", "c", "c1", "1.2", "c-1.2", "c1.-2", "c1.2.3", "2026-09-21T14:13:10Z", "1790000000"] {
            assert!(text.parse::<Cursor>().unwrap_err().contains("cursor"), "{text}");
        }
    }
}
