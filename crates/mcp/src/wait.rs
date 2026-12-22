//! Waiting for the codes in what the Mac gets after a cursor.

use std::time::Duration;

use messages_core::Message;
use tokio::time::{Instant, timeout_at};

use crate::codes::{self, Code};
use crate::reader::{Cursor, Reader};

const POLL: Duration = Duration::from_secs(1);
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
    /// The last to arrive first.
    pub found: Vec<Found>,
    /// Past every row that was looked at.
    pub next: Cursor,
}

fn is_from(found: &Found, wanted: &str) -> bool {
    let wanted = wanted.trim().to_lowercase();
    let sender = found.message.sender.as_ref();
    let said = [sender.and_then(|sender| sender.name.as_deref()), sender.map(|sender| sender.address.as_str()), found.code.domain.as_deref(), Some(&found.message.text)];
    said.into_iter().flatten().any(|said| said.to_lowercase().contains(&wanted))
}

/// `found` with the senders' names, or without when the address book takes past `deadline`.
async fn named(reader: &Reader, found: Vec<Found>, deadline: Instant) -> Vec<Found> {
    let messages = found.iter().map(|found| found.message.clone()).collect();
    match timeout_at(deadline, reader.named(messages)).await {
        Ok(messages) => found.into_iter().zip(messages).map(|(found, message)| Found { message, ..found }).collect(),
        Err(_) => found,
    }
}

/// The codes in the rows after `cursor`, as soon as there is one. None when `deadline` passes
/// without any. All it does ends there: the requests, and reading the answers.
pub async fn wait_for_code(reader: &Reader, from: Option<&str>, cursor: Cursor, deadline: Instant) -> Result<Waited, String> {
    // A server that does not answer at all is worth knowing at once. Later it is waited out.
    let first = timeout_at(deadline, reader.beyond(cursor.row)).await;
    let mut answer = Ok(first.map_err(|_| NO_ANSWER)??);
    let mut next = cursor;
    loop {
        let missed = match answer {
            Ok(arrived) => {
                let Ok(mut found) = timeout_at(deadline, codes_in(arrived.messages)).await else {
                    return Err("The timeout passed before all the messages were read. Call again with a longer one.".into());
                };
                next.row = arrived.end.row;
                if !found.is_empty() {
                    found = named(reader, found, deadline).await;
                    found.retain(|found| from.is_none_or(|from| is_from(found, from)));
                }
                if !found.is_empty() {
                    return Ok(Waited { found, next: arrived.end });
                }
                None
            }
            Err(error) => Some(error),
        };
        // From the same row each time: the text of a row can follow the row.
        let look = async {
            tokio::time::sleep(POLL).await;
            reader.beyond(cursor.row).await
        };
        answer = match timeout_at(deadline, look).await {
            Ok(answer) => answer,
            Err(_) => return missed.map_or(Ok(Waited { found: Vec::new(), next }), Err),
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
}
