//! Waiting for a code that arrives after a moment, and only for one that does.

use std::collections::HashSet;
use std::time::Duration;

use messages_core::{Message, Millis};
use tokio::time::Instant;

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

/// The codes that arrived since `since`, or since now, newest first, as soon as there is one.
/// None when `timeout` passes without any.
pub async fn wait_for_code(reader: &Reader, from: Option<&str>, since: Option<Millis>, timeout: Duration) -> Result<Option<Vec<Found>>, String> {
    let deadline = Instant::now() + timeout;
    let now = chrono::Utc::now().timestamp_millis();
    let start = since.unwrap_or(now);
    let mut arrivals = Arrivals { from: start, sent_from: start - if since.is_some() { CLOCKS } else { UNDER_WAY }, there: None };
    // A server that does not answer at all is worth knowing at once. Later it is waited out.
    let mut answer = Ok(reader.since(arrivals.sent_from).await?);
    loop {
        let missed = match answer {
            Ok(messages) => {
                let (codes, messages): (Vec<Code>, Vec<Message>) = codes_in(arrivals.take(messages)).into_iter().map(|found| (found.code, found.message)).unzip();
                if !codes.is_empty() {
                    let mut found: Vec<Found> = codes.into_iter().zip(reader.named(messages).await).map(|(code, message)| Found { code, message }).collect();
                    found.retain(|found| from.is_none_or(|from| is_from(found, from)));
                    if !found.is_empty() {
                        return Ok(Some(found));
                    }
                }
                None
            }
            Err(error) => Some(error),
        };
        if Instant::now() + POLL > deadline {
            tokio::time::sleep_until(deadline).await;
            return missed.map_or(Ok(None), Err);
        }
        tokio::time::sleep(POLL).await;
        answer = reader.since(arrivals.sent_from).await;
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
