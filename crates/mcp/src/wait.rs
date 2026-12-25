//! Waiting for the codes in what the Mac gets after a cursor.

use std::time::Duration;

use messages_core::{Message, Millis};
use rmcp::schemars::{self, JsonSchema};
use serde::Serialize;
use tokio::time::{Instant, timeout_at};

use crate::codes;
use crate::reader::{Card, Cursor, Reader, Received, TOO_FAR};

const POLL: Duration = Duration::from_secs(1);
/// How far outside the wait a time can be and still fit it: networks round, and are slow.
const TOLERANCE: Millis = 30_000;

pub const NO_ANSWER: &str = "The Messages server did not answer within the timeout.";

#[derive(Debug)]
pub struct Found {
    pub code: String,
    /// Of the site on the autofill line.
    pub domain: Option<String>,
    pub message: Message,
    pub card: Card,
}

impl Found {
    /// As the Mac has it. Empty when it has none.
    pub fn address(&self) -> &str {
        self.message.sender.as_ref().map_or("", |sender| &sender.address)
    }
}

/// Looks up who sent them. Those that are not looked up by `deadline` stay unresolved.
pub async fn look_up(reader: &Reader, found: &mut [Found], deadline: Instant) {
    let Ok(Some(cards)) = timeout_at(deadline, reader.cards()).await else { return };
    for found in found {
        if Instant::now() >= deadline {
            return;
        }
        found.card = cards.find(found.address());
        tokio::task::yield_now().await;
    }
}

/// The codes in `messages`, in the same order. Mine are none: those are codes I passed on.
/// Gives way after each message, so a deadline around it holds however many there are.
pub async fn codes_in(messages: Vec<Received>) -> Vec<Found> {
    let mut found = Vec::new();
    for Received { message, written } in messages.into_iter().filter(|received| !received.message.from_me) {
        if let Some(code) = codes::find(&message.text) {
            found.push(Found { code, domain: codes::site(&written), message, card: Card::Unresolved });
        }
        tokio::task::yield_now().await;
    }
    found
}

/// What the times on a message say about the wait it came in. They are other people's clocks,
/// and iCloud can bring an old message at any moment, so they are a hint and decide nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Timing {
    /// Every time on the message is within the wait.
    Plausible,
    /// One is not, or what time it is cannot be told: the message can be an old one.
    Uncertain,
}

/// The wait is from `start` to `end`, by the clock of the Mac.
fn timing(message: &Message, start: Option<Millis>, end: Option<Millis>) -> Timing {
    let (Some(start), Some(end)) = (start, end) else { return Timing::Uncertain };
    let fits = |at: Millis| (start - TOLERANCE..=end + TOLERANCE).contains(&at);
    if fits(message.date) && message.date_delivered.is_none_or(fits) { Timing::Plausible } else { Timing::Uncertain }
}

/// How a wait ended.
pub struct Waited {
    /// The last to arrive first.
    pub found: Vec<(Found, Timing)>,
    /// How many messages had no code that was recognised.
    pub without: usize,
    /// Past every row that was looked at.
    pub next: Cursor,
}

/// The codes in the rows after `cursor`, as soon as there is one. None when `deadline` passes
/// without any. All it does ends there: the requests, and reading the answers.
pub async fn wait_for_code(reader: &Reader, cursor: Cursor, deadline: Instant) -> Result<Waited, String> {
    // A server that does not answer at all is worth knowing at once. Later it is waited out.
    let first = timeout_at(deadline, reader.beyond(cursor.row)).await;
    let mut answer = Ok(first.map_err(|_| NO_ANSWER)??);
    // Keeps the time of `cursor`: when nothing came, the next call is still the same wait.
    let mut next = cursor;
    let mut without = 0;
    loop {
        let missed = match answer {
            Ok(arrived) => {
                let received = arrived.messages.iter().filter(|received| !received.message.from_me).count();
                let Ok(mut found) = timeout_at(deadline, codes_in(arrived.messages)).await else {
                    return Err(
                        "The timeout passed before all the messages were read. Call again with a longer one.".into()
                    );
                };
                next.row = arrived.end.row;
                without = received - found.len();
                if !found.is_empty() {
                    look_up(reader, &mut found, deadline).await;
                    let found = found.into_iter().map(|found| {
                        let timing = timing(&found.message, cursor.time, arrived.end.time);
                        (found, timing)
                    });
                    return Ok(Waited { found: found.collect(), without, next: arrived.end });
                }
                None
            }
            // Waiting does not bring it nearer.
            Err(error) if error == TOO_FAR => return Err(error),
            Err(error) => Some(error),
        };
        // From the same row each time: the text of a row can follow the row.
        let look = async {
            tokio::time::sleep(POLL).await;
            reader.beyond(cursor.row).await
        };
        answer = match timeout_at(deadline, look).await {
            Ok(answer) => answer,
            Err(_) => return missed.map_or(Ok(Waited { found: Vec::new(), without, next }), Err),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_deadline_holds_while_codes_are_looked_for() {
        let message = Message { text: "the code of 1234 and 5678 again ".repeat(40), ..Message::default() };
        let messages = (0..20_000).map(|_| Received { message: message.clone(), written: String::new() }).collect();
        assert!(tokio::time::timeout(Duration::from_millis(50), codes_in(messages)).await.is_err());
    }

    #[test]
    fn a_time_outside_the_wait_makes_a_message_uncertain() {
        const START: Millis = 1_000_000_000;
        const MINUTE: Millis = 60_000;
        for (what, date, delivered, expected) in [
            ("an iMessage", 5000, None, Timing::Plausible),
            ("an SMS", 5000, Some(6000), Timing::Plausible),
            ("an SMS the network dates early", -20_000, Some(6000), Timing::Plausible),
            ("a fast sender", 20 * MINUTE, None, Timing::Uncertain),
            ("a slow sender", -20 * MINUTE, None, Timing::Uncertain),
            ("synced late", -20 * MINUTE, Some(6000), Timing::Uncertain),
            ("synced late with its old times", -20 * MINUTE, Some(-20 * MINUTE), Timing::Uncertain),
            ("a delivery time of zero", 5000, Some(-START), Timing::Uncertain),
            ("a delivery to come", 5000, Some(20 * MINUTE), Timing::Uncertain),
            ("no date", -START, None, Timing::Uncertain),
        ] {
            let message =
                Message { date: START + date, date_delivered: delivered.map(|at| START + at), ..Message::default() };
            assert_eq!(timing(&message, Some(START), Some(START + MINUTE)), expected, "{what}");
            assert_eq!(timing(&message, None, Some(START + MINUTE)), Timing::Uncertain, "{what}, no clock");
        }
    }
}
