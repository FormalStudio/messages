//! The way to a Petrel server, as closed as the one in `reader.rs`.

use std::collections::HashMap;

use messages_core::config::ServerConfig;
use messages_core::contacts::ContactIndex;
use messages_core::petrel::map::{to_chat, to_contact, to_message};
use messages_core::petrel::{Server, describe, proto};
use messages_core::{Chat, Contact, Message, Millis};
use serde::de::DeserializeOwned;

use crate::reader::{Arrived, Cursor, MAX_SPAN, REQUEST_TIMEOUT, Received, TOO_FAR, names_somebody, usable};

/// The most the server gives in one answer.
const PAGE: usize = 500;
/// The most chats it takes in one question.
const LIST: usize = 200;

macro_rules! routes {
    ($($name:ident: $path:literal,)+) => {
        #[derive(Clone, Copy)]
        enum Route {
            $($name),+
        }

        impl Route {
            fn path(self) -> &'static str {
                match self {
                    $(Route::$name => $path),+
                }
            }
        }

        /// Every route there is, all of them GET, for the test that holds them to an allowlist.
        pub const ROUTES: &[&str] = &[$($path),+];
    };
}

routes! {
    Info: "info",
    Sync: "sync",
    Contacts: "contacts",
    Messages: "messages",
    Search: "search",
}

pub struct Petrel {
    http: reqwest::Client,
    server: Server,
}

/// A message without the names of its people.
fn plain(raw: &proto::Message) -> Message {
    to_message(raw, &ContactIndex::default(), &HashMap::new())
}

/// Not a sticker, an edit, an unsent message or something that happened to a group. Those can
/// repeat the text of an older message under a date of their own.
fn original(raw: &proto::Message) -> bool {
    raw.event.is_none() && raw.sticker_on.is_none() && raw.edited_at.is_none() && raw.unsent_at.is_none()
}

fn received(messages: &[proto::Message]) -> Vec<Received> {
    messages
        .iter()
        .filter(|message| original(message))
        .map(|message| Received { message: plain(message), written: message.text() })
        .collect()
}

impl Petrel {
    pub fn new(server: &ServerConfig) -> Result<Self, String> {
        let server = Server::new(&server.url, &server.password)
            .map_err(|error| format!("The Messages server cannot be asked: {error}."))?;
        let http = server.http().map_err(|error| error.to_string())?;
        Ok(Self { http, server })
    }

    async fn ask<T: DeserializeOwned>(&self, route: Route, query: &[(&str, String)]) -> Result<T, String> {
        self.ask_at(route, query).await.map(|(data, _)| data)
    }

    /// The answer, and what time the server had.
    async fn ask_at<T: DeserializeOwned>(
        &self,
        route: Route,
        query: &[(&str, String)],
    ) -> Result<(T, Option<Millis>), String> {
        let lost = |error| format!("The Messages server cannot be reached: {}", describe(error));
        let request =
            self.server.request(&self.http, reqwest::Method::GET, &[route.path()], query).timeout(REQUEST_TIMEOUT);
        let response = request.send().await.map_err(lost)?;
        let date = response
            .headers()
            .get(reqwest::header::DATE)
            .and_then(|date| chrono::DateTime::parse_from_rfc2822(date.to_str().ok()?).ok());
        let status = response.status();
        let body = response.bytes().await.map_err(lost)?;
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err("The Messages server refused the pairing link.".into());
        }
        if status != reqwest::StatusCode::OK {
            return Err(format!("The Messages server answered with status {}.", status.as_u16()));
        }
        let data =
            serde_json::from_slice(&body).map_err(|_| "The Messages server sent something unreadable.".to_owned())?;
        Ok((data, date.map(|date| date.timestamp_millis())))
    }

    /// The address book, and whether that is all of it.
    pub async fn contacts(&self) -> Result<(Vec<Contact>, bool), String> {
        let raw: Vec<proto::Contact> = self.ask(Route::Contacts, &[]).await?;
        let contacts: Vec<Contact> = raw.iter().map(|raw| to_contact(raw, None)).collect();
        let whole = contacts.iter().flat_map(|contact| &contact.addresses).all(|address| usable(address))
            && names_somebody(&contacts);
        Ok((contacts, whole))
    }

    pub async fn chats(&self) -> Result<Vec<Chat>, String> {
        let sync: proto::Sync = self.ask(Route::Sync, &[]).await?;
        Ok(sync.chats.iter().map(|raw| to_chat(raw, None, &ContactIndex::default(), &HashMap::new())).collect())
    }

    pub async fn since(&self, after: Millis) -> Result<Vec<Received>, String> {
        let mut found: Vec<proto::Message> = Vec::new();
        loop {
            // `since` itself is not in the answer.
            let mut query = vec![("since", (after - 1).to_string()), ("limit", PAGE.to_string())];
            query.extend(found.last().map(|last| ("before", last.position().to_string())));
            let page: proto::Page = self.ask(Route::Search, &query).await?;
            let last = !page.more || page.messages.is_empty();
            found.extend(page.messages);
            if last {
                return Ok(received(&found));
            }
        }
    }

    pub async fn beyond(&self, row: i64) -> Result<Arrived, String> {
        let mut found: Vec<proto::Message> = Vec::new();
        let mut end = Cursor { row, time: None };
        loop {
            let query = [("after_row", end.row.to_string()), ("limit", PAGE.to_string())];
            let (page, time) = self.ask_at::<proto::Page>(Route::Messages, &query).await?;
            end.time = end.time.or(time);
            end.row = page.messages.iter().map(|message| message.row).fold(end.row, i64::max);
            let more = page.more && !page.messages.is_empty();
            if end.row - row > MAX_SPAN || (more && self.head().await?.row - row > MAX_SPAN) {
                return Err(TOO_FAR.to_owned());
            }
            found.extend(page.messages);
            if !more {
                break;
            }
        }
        found.reverse();
        Ok(Arrived { messages: received(&found), end })
    }

    pub async fn head(&self) -> Result<Cursor, String> {
        let (info, time) = self.ask_at::<proto::Info>(Route::Info, &[]).await?;
        Ok(Cursor { row: info.row, time })
    }

    pub async fn messages(
        &self,
        text: Option<&str>,
        chats: Option<Vec<String>>,
        limit: usize,
    ) -> Result<Vec<Message>, String> {
        let query: Vec<(&str, String)> =
            [("limit", limit.to_string())].into_iter().chain(text.map(|text| ("q", text.to_owned()))).collect();
        let mut found: Vec<proto::Message> = Vec::new();
        match chats {
            None => found = self.ask::<proto::Page>(Route::Search, &query).await?.messages,
            Some(chats) => {
                for chats in chats.chunks(LIST) {
                    let query: Vec<_> = query.iter().cloned().chain([("chat", chats.join(","))]).collect();
                    found.extend(self.ask::<proto::Page>(Route::Search, &query).await?.messages);
                }
            }
        }
        found.sort_by_key(|message| std::cmp::Reverse(message.position()));
        found.truncate(limit);
        Ok(found.iter().map(plain).collect())
    }
}
