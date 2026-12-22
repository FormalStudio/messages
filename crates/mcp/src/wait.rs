//! Waiting for a code that arrives after a moment, and only for one that does.

use std::collections::HashSet;
use std::time::Duration;

use messages_core::{Message, Millis};
use tokio::time::{Instant, timeout_at};

use crate::codes::{self, Code};
use crate::reader::{Look, MAX_SKEW, Reader};

const POLL: Duration = Duration::from_secs(1);
/// A message can be dated a little before it was asked for, when the clock of the sender is off.
const CLOCKS: Millis = 30_000;

pub const NO_ANSWER: &str = "The Messages server did not answer within the timeout.";

#[derive(Debug)]
pub struct Found {
    pub code: Code,
    pub message: Message,
}

/// The codes in `messages`, in the same order. Mine are none: those are codes I passed on.
/// Gives way after each message, so a deadline around it holds however many there are.
pub async fn codes_in(messages: Vec<Message>) -> Vec<Found> {
    let mut found = Vec::new();
    for message in messages.into_iter().filter(|message| !message.from_me) {
        if let Some(code) = codes::find(&message.text) {
            found.push(Found { code, message });
        }
        tokio::task::yield_now().await;
    }
    found
}

/// How a wait ended.
pub struct Waited {
    /// Every new code, the newest first.
    pub found: Vec<Found>,
    /// The `since` that has all of these behind it.
    pub since: Millis,
}

/// When the Mac got it, which it does not note for every message.
fn arrived(message: &Message) -> Millis {
    message.date_delivered.unwrap_or(message.date)
}

fn is_from(found: &Found, wanted: &str) -> bool {
    let wanted = wanted.trim().to_lowercase();
    let sender = found.message.sender.as_ref();
    let said = [sender.and_then(|sender| sender.name.as_deref()), sender.map(|sender| sender.address.as_str()), found.code.domain.as_deref(), Some(&found.message.text)];
    said.into_iter().flatten().any(|said| said.to_lowercase().contains(&wanted))
}

/// Which messages are new.
struct Arrivals {
    /// By the server's clock.
    since: Millis,
    /// What was there at the first look, None before it.
    there: Option<HashSet<String>>,
}

impl Arrivals {
    /// Nothing dated before this counts, whenever it arrived: iCloud can bring the Mac an old
    /// message at any time. The Mac's clock dates some messages and the sender's others, so
    /// this goes by whichever is behind.
    fn oldest(&self, skew: Millis) -> Millis {
        self.since - skew.max(0) - CLOCKS
    }

    /// What the first look did not have arrived after it, whatever the clocks say. What it had
    /// counts only from `since` on. The Mac notes when it got an SMS; the rest has one date.
    fn take(&mut self, Look { messages, skew }: Look) -> Vec<Message> {
        let oldest = self.oldest(skew);
        let there = self.there.get_or_insert_with(|| messages.iter().map(|message| message.guid.clone()).collect());
        messages.into_iter().filter(|message| message.date >= oldest && (!there.contains(&message.guid) || arrived(message) >= self.since)).collect()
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

/// The codes that arrived since `since`, by the server's clock, as soon as there is one. None
/// when `deadline` passes without any. All it does ends there: the requests, and reading the
/// answers.
pub async fn wait_for_code(reader: &Reader, from: Option<&str>, since: Millis, deadline: Instant) -> Result<Waited, String> {
    let mut arrivals = Arrivals { since, there: None };
    // A server that does not answer at all is worth knowing at once. Later it is waited out.
    let first = timeout_at(deadline, reader.since(arrivals.oldest(MAX_SKEW))).await;
    let mut answer = Ok(first.map_err(|_| NO_ANSWER)??);
    let mut skew = 0;
    loop {
        let missed = match answer {
            Ok(look) => {
                skew = look.skew;
                let Ok(mut found) = timeout_at(deadline, codes_in(arrivals.take(look))).await else {
                    return Err("The timeout passed before all the messages were read. Call again with a longer one.".into());
                };
                if !found.is_empty() {
                    found = named(reader, found, deadline).await;
                    found.retain(|found| from.is_none_or(|from| is_from(found, from)));
                }
                found.sort_by_key(|found| std::cmp::Reverse(arrived(&found.message)));
                if let Some(newest) = found.first() {
                    let since = since.max(arrived(&newest.message) + 1);
                    return Ok(Waited { found, since });
                }
                None
            }
            Err(error) => Some(error),
        };
        let next = async {
            tokio::time::sleep(POLL).await;
            reader.since(arrivals.oldest(skew)).await
        };
        answer = match timeout_at(deadline, next).await {
            Ok(answer) => answer,
            Err(_) => return missed.map_or(Ok(Waited { found: Vec::new(), since }), Err),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(guid: &str, date: Millis, delivered: Option<Millis>) -> Message {
        Message { guid: guid.into(), date, date_delivered: delivered, ..Message::default() }
    }

    fn taken(arrivals: &mut Arrivals, skew: Millis, messages: Vec<Message>) -> Vec<String> {
        arrivals.take(Look { messages, skew }).into_iter().map(|message| message.guid).collect()
    }

    #[tokio::test]
    async fn a_deadline_holds_while_codes_are_looked_for() {
        let messages = (0..20_000).map(|n| Message { guid: n.to_string(), text: "the code of 1234 and 5678 again ".repeat(40), ..Message::default() }).collect();
        assert!(tokio::time::timeout(Duration::from_millis(50), codes_in(messages)).await.is_err());
    }

    #[test]
    fn only_what_arrives_after_the_moment_counts() {
        let mut arrivals = Arrivals { since: 100_000, there: None };
        let first = vec![
            message("before", 99_000, Some(99_500)),
            message("undated", 99_000, None),
            message("between", 101_000, None),
            message("late", 99_000, Some(100_500)),
            message("backfill", 10_000, Some(100_500)),
        ];
        assert_eq!(taken(&mut arrivals, 0, first), ["between", "late"]);
        let then = vec![message("undated", 99_000, None), message("new", 99_000, None), message("old", 10_000, None)];
        assert_eq!(taken(&mut arrivals, 0, then), ["new"]);
    }

    /// The Mac's clock is behind and the sender's is right: the code before `since` has a later
    /// date than the moment does by the Mac's clock.
    #[test]
    fn the_arrival_is_by_the_clock_of_the_mac() {
        let mut arrivals = Arrivals { since: 820_000, there: None };
        let first = vec![message("before", 990_000, Some(810_000)), message("after", 1_005_000, Some(825_000))];
        assert_eq!(taken(&mut arrivals, -180_000, first), ["after"]);
    }
}
