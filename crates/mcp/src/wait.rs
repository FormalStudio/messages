//! Waiting for a code that arrives after a moment, and only for one that does.

use std::time::Duration;

use messages_core::{Message, Millis};
use tokio::time::{Instant, timeout_at};

use crate::codes::{self, Code};
use crate::reader::{MAX_SKEW, Reader, SKEW_PRECISION};

const POLL: Duration = Duration::from_secs(1);
/// An SMS is dated by the network it came through, whose clock can be a little off.
const CLOCKS: Millis = 30_000;
/// A message from further in the future than this has no date to go by.
const AHEAD: Millis = 60_000;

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
    /// How many messages with a code have no time that says whether they are new.
    pub unclear: usize,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Age {
    New,
    Old,
    Unclear,
}

/// Whether `message` is from after `since`, going by the times on it and never by when it was
/// first seen: the Mac can get an old message from iCloud at any moment.
///
/// `since` and `date_delivered` are by the Mac's clock. The date is the sender's or the
/// network's, so it is compared with `since` as both clocks have it. `now` is the later of them.
fn age(message: &Message, since: Millis, skew: Millis, now: Millis) -> Age {
    let usable = |at: Millis| at > 0 && at <= now + AHEAD;
    let roughly = if skew == 0 { 0 } else { SKEW_PRECISION };
    let (least, most) = (since - skew.max(0) - roughly, since - skew.min(0) + roughly);
    match message.date_delivered.filter(|at| usable(*at)) {
        Some(delivered) if delivered >= since && message.date >= least - CLOCKS => Age::New,
        Some(_) => Age::Old,
        None if !usable(message.date) => Age::Unclear,
        None if message.date >= most => Age::New,
        None if message.date >= least => Age::Unclear,
        None => Age::Old,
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
    // What `age` can call new is never dated before this.
    let oldest = |skew: Millis| since - skew.max(0) - CLOCKS;
    // A server that does not answer at all is worth knowing at once. Later it is waited out.
    let first = timeout_at(deadline, reader.since(oldest(MAX_SKEW))).await;
    let mut answer = Ok(first.map_err(|_| NO_ANSWER)??);
    let mut skew = 0;
    let mut unclear = 0;
    loop {
        let missed = match answer {
            Ok(look) => {
                skew = look.skew;
                let local = chrono::Utc::now().timestamp_millis();
                let age = |message: &Message| age(message, since, skew, local.max(local + skew));
                let mut messages = look.messages;
                messages.retain(|message| age(message) != Age::Old);
                let Ok(mut found) = timeout_at(deadline, codes_in(messages)).await else {
                    return Err("The timeout passed before all the messages were read. Call again with a longer one.".into());
                };
                if !found.is_empty() {
                    found = named(reader, found, deadline).await;
                    found.retain(|found| from.is_none_or(|from| is_from(found, from)));
                }
                let all = found.len();
                found.retain(|found| age(&found.message) == Age::New);
                unclear = all - found.len();
                found.sort_by_key(|found| std::cmp::Reverse(arrived(&found.message)));
                if let Some(newest) = found.first() {
                    let since = since.max(arrived(&newest.message) + 1);
                    return Ok(Waited { found, since, unclear });
                }
                None
            }
            Err(error) => Some(error),
        };
        let next = async {
            tokio::time::sleep(POLL).await;
            reader.since(oldest(skew)).await
        };
        answer = match timeout_at(deadline, next).await {
            Ok(answer) => answer,
            Err(_) => return missed.map_or(Ok(Waited { found: Vec::new(), since, unclear }), Err),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_deadline_holds_while_codes_are_looked_for() {
        let messages = (0..20_000).map(|n| Message { guid: n.to_string(), text: "the code of 1234 and 5678 again ".repeat(40), ..Message::default() }).collect();
        assert!(tokio::time::timeout(Duration::from_millis(50), codes_in(messages)).await.is_err());
    }

    #[test]
    fn only_a_time_from_after_the_cutoff_makes_a_message_new() {
        const SINCE: Millis = 1_000_000;
        const MINUTE: Millis = 60_000;
        for (what, skew, date, delivered, expected) in [
            ("an SMS from before", 0, -5000, Some(-4000), Age::Old),
            ("an SMS from after", 0, 5000, Some(6000), Age::New),
            ("an SMS the network dates early", 0, -2000, Some(3000), Age::New),
            ("an old SMS that iCloud brings now", 0, -10 * MINUTE, Some(3000), Age::Old),
            ("at the cutoff itself", 0, 0, Some(0), Age::New),
            ("an iMessage from before", 0, -1, None, Age::Old),
            ("an iMessage from after", 0, 1, None, Age::New),
            // The clock of the Mac is three minutes slow and the sender's is right.
            ("an SMS from before, slow", -3 * MINUTE, 2 * MINUTE, Some(-MINUTE), Age::Old),
            ("an SMS from after, slow", -3 * MINUTE, 3 * MINUTE + 5000, Some(5000), Age::New),
            ("an iMessage from before, slow", -3 * MINUTE, 2 * MINUTE, None, Age::Unclear),
            ("an iMessage from after, slow", -3 * MINUTE, 3 * MINUTE + 5000, None, Age::New),
            // Three minutes fast.
            ("an SMS from before, fast", 3 * MINUTE, -4 * MINUTE, Some(-MINUTE), Age::Old),
            ("an SMS from after, fast", 3 * MINUTE, -3 * MINUTE + 5000, Some(5000), Age::New),
            ("an iMessage from before, fast", 3 * MINUTE, -4 * MINUTE, None, Age::Old),
            ("an iMessage from after, fast", 3 * MINUTE, -3 * MINUTE + 5000, None, Age::Unclear),
            ("no date", 0, -SINCE, None, Age::Unclear),
            ("a date in the future", 0, 60 * MINUTE, None, Age::Unclear),
            ("a delivery in the future", 0, -5000, Some(60 * MINUTE), Age::Old),
        ] {
            let message = Message { date: SINCE + date, date_delivered: delivered.map(|at| SINCE + at), ..Message::default() };
            assert_eq!(age(&message, SINCE, skew, SINCE + 5 * MINUTE), expected, "{what}");
        }
    }
}
