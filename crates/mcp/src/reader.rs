//! The only way from here to the BlueBubbles server. Every request goes through `Reader::ask`,
//! which takes a `Route`: a closed list of the routes that only look something up. There is no
//! function that takes a path or a method, so a request that changes something cannot be
//! written without adding it to this list, and `tests/stdio.rs` compares the list with the one
//! it allows. The core's transport is not used for the same reason, and because it saves
//! photos into the app's cache.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use messages_core::bluebubbles::client::build_search_where;
use messages_core::bluebubbles::map::{MapOptions, RawChat, RawContact, RawMessage, parse_json, to_chat, to_contact, to_message};
use messages_core::config::ServerConfig;
use messages_core::contacts::ContactIndex;
use messages_core::conversations::{Grouping, conversation_guid, conversation_members, group_chats};
use messages_core::transport::SearchFilters;
use messages_core::{Chat, Contact, Message, Millis};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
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
}

#[derive(Default)]
struct Book {
    contacts: Vec<Contact>,
    next_read: Option<Instant>,
}

/// How far apart the two clocks may be. More than this is a clock to set right.
pub const MAX_SKEW: Millis = 10 * 60_000;

/// The date on an answer is in whole seconds, and the server renews it about once a second.
pub const SKEW_PRECISION: Millis = 2000;

/// The clock of the server, from the date on an answer.
#[derive(Clone, Copy)]
struct Clock {
    /// How far it is ahead of this one.
    skew: Millis,
    /// What it said when the answer came.
    now: Millis,
}

impl Clock {
    /// What is new cannot be told without a clock, or when the two are far apart.
    fn sound(clock: Option<Self>) -> Result<Self, String> {
        let clock = clock.ok_or("The Messages server does not tell what time it has.")?;
        if clock.skew.abs() > MAX_SKEW {
            let side = if clock.skew > 0 { "ahead of" } else { "behind" };
            return Err(format!("The clock of the Mac is {} minutes {side} the one here, so what is new cannot be told. Set the wrong one right.", clock.skew.abs() / 60_000));
        }
        Ok(clock)
    }
}

/// What the server had, and how far its clock was ahead of this one.
pub struct Look {
    pub messages: Vec<Message>,
    pub skew: Millis,
}

/// The least difference that explains `date`, the server's clock at some moment between `sent`
/// and `received`.
fn skew(date: Millis, sent: Millis, received: Millis) -> Millis {
    0.max(date - received).min(date + SKEW_PRECISION - sent)
}

fn now() -> Millis {
    chrono::Utc::now().timestamp_millis()
}

pub struct Reader {
    http: reqwest::Client,
    base: reqwest::Url,
    password: String,
    book: tokio::sync::Mutex<Book>,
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
    raw.item_type == 0 && empty(&raw.associated_message_guid) && empty(&raw.associated_message_type) && raw.date_edited.is_none() && raw.date_retracted.is_none()
}

fn name(messages: Vec<Message>, names: &ContactIndex) -> Vec<Message> {
    messages.into_iter().map(|message| names.relabel_message(&message).unwrap_or(message)).collect()
}

impl Reader {
    pub fn new(server: ServerConfig) -> Result<Self, String> {
        let typed = server.url.trim();
        let base = reqwest::Url::parse(typed)
            .ok()
            .filter(|url| url.has_host() && matches!(url.scheme(), "http" | "https"))
            .or_else(|| reqwest::Url::parse(&format!("http://{typed}")).ok().filter(reqwest::Url::has_host))
            .ok_or("The server address is not a URL.")?;
        // A redirect would hand the password to whoever it points at.
        let http = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(REQUEST_TIMEOUT).build().map_err(|error| error.to_string())?;
        Ok(Self { http, base, password: server.password, book: tokio::sync::Mutex::default() })
    }

    async fn ask<T: DeserializeOwned>(&self, route: Route, filters: Option<Value>) -> Result<T, String> {
        self.ask_at(route, filters).await.map(|(data, _)| data)
    }

    async fn ask_at<T: DeserializeOwned>(&self, route: Route, filters: Option<Value>) -> Result<(T, Option<Clock>), String> {
        // reqwest puts the URL, and so the password, in its errors.
        let plain = |error: reqwest::Error| {
            let error = error.without_url();
            let cause = std::iter::successors(std::error::Error::source(&error), |error| error.source()).last();
            format!("The Messages server cannot be reached: {}", cause.map_or_else(|| error.to_string(), ToString::to_string))
        };
        let (method, path) = route.parts();
        let mut url = self.base.clone();
        url.set_path(path);
        let mut request = self.http.request(method, url).query(&[("password", &self.password)]);
        if let Some(filters) = filters {
            request = request.json(&filters);
        }
        let sent = now();
        let response = request.send().await.map_err(plain)?;
        let date = response.headers().get(reqwest::header::DATE).and_then(|date| chrono::DateTime::parse_from_rfc2822(date.to_str().ok()?).ok());
        let received = now();
        let clock = date.map(|date| skew(date.timestamp_millis(), sent, received)).map(|skew| Clock { skew, now: received + skew });
        let status = response.status();
        let body = response.bytes().await.map_err(plain)?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err("The Messages server refused the password.".into());
        }
        if !status.is_success() {
            return Err(format!("The Messages server answered with status {}.", status.as_u16()));
        }
        let envelope: Envelope<T> = parse_json(&body).map_err(|_| "The Messages server sent something unreadable.".to_owned())?;
        if envelope.encrypted == Some(true) {
            return Err("Turn off \"Encrypt communications\" in the BlueBubbles server settings.".into());
        }
        envelope.data.map(|data| (data, clock)).ok_or_else(|| "The Messages server sent no data.".into())
    }

    /// The address book, or what is left of the last one when the server does not give it.
    async fn contacts(&self) -> Vec<Contact> {
        let mut book = self.book.lock().await;
        if book.next_read.is_none_or(|next| Instant::now() >= next) {
            let answer = tokio::time::timeout(CONTACTS_TIMEOUT, self.ask::<Vec<RawContact>>(Route::Contacts, None)).await;
            let read = matches!(answer, Ok(Ok(_)));
            book.next_read = Some(Instant::now() + if read { CONTACTS_TTL } else { CONTACTS_RETRY });
            if let Ok(Ok(raw)) = answer {
                book.contacts = raw.iter().map(|raw| to_contact(raw, None)).collect();
            }
        }
        book.contacts.clone()
    }

    pub async fn chats(&self) -> Result<Chats, String> {
        let filters = json!({ "with": ["participants", "lastmessage"], "sort": "lastmessage", "limit": CHAT_LIMIT, "offset": 0 });
        let (raw, contacts) = tokio::join!(self.ask::<Vec<RawChat>>(Route::Chats, Some(filters)), self.contacts());
        let mut all: Vec<Chat> = raw?.iter().map(|raw| to_chat(raw, &MapOptions::default())).collect();
        let index = ContactIndex::new(&contacts).among(&all);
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

    /// Newest first, one request.
    async fn page(&self, text: Option<&str>, filters: &SearchFilters, limit: u32, offset: u32) -> Result<(Vec<RawMessage>, Option<Clock>), String> {
        let mut clauses: Vec<Value> =
            build_search_where(filters).into_iter().map(|clause| json!({ "statement": clause.statement, "args": clause.args.unwrap_or_else(|| json!({})) })).collect();
        if let Some(text) = text {
            clauses.push(json!({ "statement": "message.text LIKE :text COLLATE NOCASE", "args": { "text": format!("%{text}%") } }));
        }
        let mut body = json!({ "with": ["chats", "attachments"], "sort": "DESC", "limit": limit, "offset": offset });
        if !clauses.is_empty() {
            body["where"] = Value::Array(clauses);
        }
        if let Some(after) = filters.after {
            body["after"] = json!(after);
        }
        self.ask_at(Route::Messages, Some(body)).await
    }

    /// Every message as it was first sent, dated from `after` on by the server's clock, newest first.
    pub async fn since(&self, after: Millis) -> Result<Look, String> {
        let filters = SearchFilters { after: Some(after), ..SearchFilters::default() };
        let (mut rows, clock) = self.page(None, &filters, MESSAGE_LIMIT, 0).await?;
        let Clock { skew, .. } = Clock::sound(clock)?;
        let mut last = rows.len();
        while last == MESSAGE_LIMIT as usize {
            let (page, _) = self.page(None, &filters, MESSAGE_LIMIT, rows.len() as u32).await?;
            last = page.len();
            rows.extend(page);
        }
        // One that arrives between two pages moves the rest down, so the next page repeats a row.
        let mut seen = HashSet::new();
        rows.retain(|row| seen.insert(row.guid.clone()) && original(row));
        Ok(Look { messages: rows.iter().map(plain).collect(), skew })
    }

    /// What time the server has, from the smallest thing that can be asked.
    pub async fn time(&self) -> Result<Millis, String> {
        let (_, clock) = self.page(None, &SearchFilters::default(), 1, 0).await?;
        Clock::sound(clock).map(|clock| clock.now)
    }

    /// The newest `limit` messages that say something: a tapback is a row of its own on the server.
    pub async fn messages(&self, text: Option<&str>, chats: Option<Vec<String>>, limit: usize) -> Result<Vec<Message>, String> {
        let filters = SearchFilters { chat_guids: chats, ..SearchFilters::default() };
        let mut found = Vec::new();
        for page in 0..PAGES {
            let (rows, _) = self.page(text, &filters, PAGE, page * PAGE).await?;
            let last = rows.len() < PAGE as usize;
            // `%` and `_` in the text are wildcards to the server.
            let said = |message: &Message| text.is_none_or(|text| message.text.to_lowercase().contains(&text.to_lowercase()));
            found.extend(rows.iter().map(plain).filter(|message| message.reaction.is_none() && message.group_event.is_none() && said(message)));
            if last || found.len() >= limit {
                break;
            }
        }
        found.truncate(limit);
        Ok(found)
    }

    /// `messages` with the senders' names from the address book.
    pub async fn named(&self, messages: Vec<Message>) -> Vec<Message> {
        name(messages, &ContactIndex::new(&self.contacts().await))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks_differ_only_by_what_a_date_cannot_explain() {
        // Right, with the date rounded down and renewed late.
        assert_eq!(skew(100_000, 100_900, 100_950), 0);
        assert_eq!(skew(100_000, 101_900, 101_950), 0);
        // Right, and slow to answer.
        assert_eq!(skew(103_000, 100_000, 105_000), 0);
        assert_eq!(skew(280_000, 100_000, 100_100), 179_900);
        assert_eq!(skew(100_000, 280_000, 280_100), -178_000);
    }
}
