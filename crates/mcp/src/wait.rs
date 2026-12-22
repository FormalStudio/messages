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
/// Without a `since` the code can have been asked for well before the call. A message older
/// than this is one the Mac only now got from iCloud.
const UNDER_WAY: Millis = 5 * 60_000;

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
    /// The code that arrived first.
    pub first: Option<Found>,
    /// How many others arrived with it.
    pub more: usize,
    /// From when on it looked, by this machine's clock.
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

/// Which messages are new. All times but the server's are by this machine's clock.
struct Arrivals {
    since: Option<Millis>,
    /// `since`, or when the wait began.
    start: Millis,
    /// What was there at the first look, None before it.
    there: Option<HashSet<String>>,
}

impl Arrivals {
    /// Nothing dated before this counts, whenever it arrived: iCloud can bring the Mac an old
    /// message at any time. The Mac's clock dates some messages and the sender's others, so
    /// this goes by whichever is behind.
    fn oldest(&self, skew: Millis) -> Millis {
        self.start + skew.min(0) - if self.since.is_some() { CLOCKS } else { UNDER_WAY }
    }

    /// What the first look did not have arrived after it, whatever the clocks say. What it had
    /// counts only from `since` on. The Mac notes when it got an SMS; the rest has one date.
    fn take(&mut self, Look { messages, skew }: Look) -> Vec<Message> {
        let oldest = self.oldest(skew);
        let there = self.there.get_or_insert_with(|| messages.iter().map(|message| message.guid.clone()).collect());
        let in_time = |message: &Message| self.since.is_some_and(|since| arrived(message) >= since + skew);
        messages.into_iter().filter(|message| message.date >= oldest && (!there.contains(&message.guid) || in_time(message))).collect()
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

/// The first code that arrived since `since`, or since now, as soon as there is one. None when
/// `deadline` passes without any. All it does ends there: the requests, and reading the answers.
pub async fn wait_for_code(reader: &Reader, from: Option<&str>, since: Option<Millis>, deadline: Instant) -> Result<Waited, String> {
    let mut arrivals = Arrivals { since, start: since.unwrap_or_else(|| chrono::Utc::now().timestamp_millis()), there: None };
    // A server that does not answer at all is worth knowing at once. Later it is waited out.
    let first = timeout_at(deadline, reader.since(arrivals.oldest(-MAX_SKEW))).await;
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
                // The server gives the newest first, and one look can bring several.
                found.reverse();
                found.sort_by_key(|found| arrived(&found.message));
                let more = found.len().saturating_sub(1);
                if let Some(first) = found.into_iter().next() {
                    return Ok(Waited { first: Some(first), more, since: arrivals.start });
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
            Err(_) => return missed.map_or(Ok(Waited { first: None, more: 0, since: arrivals.start }), Err),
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
        let mut arrivals = Arrivals { since: Some(100_000), start: 100_000, there: None };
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

    #[test]
    fn without_a_moment_what_was_there_is_old_whatever_its_date() {
        let mut arrivals = Arrivals { since: None, start: 1_000_000, there: None };
        assert!(taken(&mut arrivals, 0, vec![message("there", 1_000_500, Some(1_000_500))]).is_empty());
        let then = vec![message("there", 1_000_500, Some(1_000_500)), message("new", 990_000, Some(999_000)), message("backfill", 600_000, None)];
        assert_eq!(taken(&mut arrivals, 0, then), ["new"]);
    }

    /// The Mac's clock is behind and the sender's is right: the code before `since` has a later
    /// date than the moment does by the Mac's clock.
    #[test]
    fn the_arrival_is_by_the_clock_of_the_mac() {
        let mut arrivals = Arrivals { since: Some(1_000_000), start: 1_000_000, there: None };
        let first = vec![message("before", 990_000, Some(810_000)), message("after", 1_005_000, Some(825_000))];
        assert_eq!(taken(&mut arrivals, -180_000, first), ["after"]);
    }
}
