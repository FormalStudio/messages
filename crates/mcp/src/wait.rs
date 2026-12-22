//! Waiting for a code that arrives after a moment, and only for one that does.

use std::collections::HashSet;
use std::time::Duration;

use messages_core::{Message, Millis};
use tokio::time::{Instant, timeout_at};

use crate::codes::{self, Code};
use crate::reader::Reader;

const POLL: Duration = Duration::from_secs(1);
/// A message can be dated a little before it was asked for, when the clocks of the sender and
/// this machine differ.
const CLOCKS: Millis = 30_000;
/// Without a `since` the code can have been asked for well before the call. A message older
/// than this is one the Mac only now got from iCloud.
const UNDER_WAY: Millis = 5 * 60_000;

#[derive(Debug)]
pub struct Found {
    pub code: Code,
    pub message: Message,
}

/// The codes in `messages`, in the same order. Mine are none: those are codes I passed on.
pub fn codes_in(messages: Vec<Message>) -> Vec<Found> {
    messages.into_iter().filter(|message| !message.from_me).filter_map(|message| Some(Found { code: codes::find(&message.text)?, message })).collect()
}

fn is_from(found: &Found, wanted: &str) -> bool {
    let wanted = wanted.trim().to_lowercase();
    let sender = found.message.sender.as_ref();
    let said = [sender.and_then(|sender| sender.name.as_deref()), sender.map(|sender| sender.address.as_str()), found.code.domain.as_deref(), Some(&found.message.text)];
    said.into_iter().flatten().any(|said| said.to_lowercase().contains(&wanted))
}

struct Arrivals {
    /// Nothing that arrived before this counts.
    from: Millis,
    /// Nothing sent before this counts, whenever it arrived.
    sent_from: Millis,
    /// What was there at the first look, None before it.
    there: Option<HashSet<String>>,
}

impl Arrivals {
    /// The Mac notes when a message got to it, though not for every kind; one without that
    /// date arrived now if the first look did not have it, and else when it was sent.
    fn counts(&self, message: &Message) -> bool {
        let arrived = match message.date_delivered {
            Some(delivered) => delivered.max(message.date) >= self.from,
            None => message.date >= self.from || self.there.as_ref().is_some_and(|there| !there.contains(&message.guid)),
        };
        arrived && message.date >= self.sent_from
    }

    fn take(&mut self, messages: Vec<Message>) -> Vec<Message> {
        let there = messages.iter().map(|message| message.guid.clone()).collect();
        let new = messages.into_iter().filter(|message| self.counts(message)).collect();
        self.there.get_or_insert(there);
        new
    }
}

/// `found` with the senders' names, or without when the address book takes past `deadline`.
async fn named(reader: &Reader, found: Vec<Found>, deadline: Instant) -> Vec<Found> {
    let messages = found.iter().map(|found| found.message.clone()).collect();
    match timeout_at(deadline, reader.named(messages)).await {
        Ok(messages) => found.into_iter().zip(messages).map(|(found, message)| Found { message, ..found }).collect(),
        Err(_) => found,
    }
}

/// The codes that arrived since `since`, or since now, newest first, as soon as there is one.
/// None when `timeout` passes without any. Every request ends at the timeout too.
pub async fn wait_for_code(reader: &Reader, from: Option<&str>, since: Option<Millis>, timeout: Duration) -> Result<Option<Vec<Found>>, String> {
    let deadline = Instant::now() + timeout;
    let now = chrono::Utc::now().timestamp_millis();
    let start = since.unwrap_or(now);
    let mut arrivals = Arrivals { from: start, sent_from: start - if since.is_some() { CLOCKS } else { UNDER_WAY }, there: None };
    // A server that does not answer at all is worth knowing at once. Later it is waited out.
    let first = timeout_at(deadline, reader.since(arrivals.sent_from)).await;
    let mut answer = Ok(first.map_err(|_| "The Messages server did not answer within the timeout.")??);
    loop {
        let missed = match answer {
            Ok(messages) => {
                let mut found = codes_in(arrivals.take(messages));
                if !found.is_empty() {
                    found = named(reader, found, deadline).await;
                    found.retain(|found| from.is_none_or(|from| is_from(found, from)));
                }
                if !found.is_empty() {
                    return Ok(Some(found));
                }
                None
            }
            Err(error) => Some(error),
        };
        let next = async {
            tokio::time::sleep(POLL).await;
            reader.since(arrivals.sent_from).await
        };
        answer = match timeout_at(deadline, next).await {
            Ok(answer) => answer,
            Err(_) => return missed.map_or(Ok(None), Err),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(guid: &str, date: Millis, delivered: Option<Millis>) -> Message {
        Message { guid: guid.into(), date, date_delivered: delivered, ..Message::default() }
    }

    #[test]
    fn only_what_arrives_after_the_moment_counts() {
        let mut arrivals = Arrivals { from: 100_000, sent_from: 70_000, there: None };
        let first = arrivals.take(vec![
            message("before", 99_000, Some(99_500)),
            message("undated", 99_000, None),
            message("between", 101_000, None),
            message("late", 99_000, Some(100_500)),
            message("backfill", 10_000, Some(100_500)),
        ]);
        assert_eq!(first.iter().map(|m| m.guid.as_str()).collect::<Vec<_>>(), ["between", "late"]);
        let then = arrivals.take(vec![message("undated", 99_000, None), message("new", 99_000, None), message("old", 10_000, None)]);
        assert_eq!(then.iter().map(|m| m.guid.as_str()).collect::<Vec<_>>(), ["new"]);
    }
}
