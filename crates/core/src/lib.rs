//! Everything that is not pixels. No UI dependency, ever: a second frontend
//! imports this crate and gets the whole backend.

pub mod agent;
pub mod assistant;
mod attachments;
pub mod bluebubbles;
pub mod cache;
pub mod clipboard;
pub mod config;
pub mod contacts;
pub mod conversations;
pub mod dedupe;
pub mod demo;
pub mod export;
pub mod findmy;
pub mod format;
pub mod fuzzy;
mod gif;
pub mod gifs;
pub mod image;
mod locks;
pub mod media;
pub mod model;
mod new_message;
pub mod notify;
pub mod open;
pub mod petrel;
pub mod private;
pub mod process;
pub mod search;
pub mod store;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod transport;
#[cfg(windows)]
pub mod windows;

pub use model::*;
pub use new_message::{NewMessage, NotStarted, Recipient};
pub use store::{AppState, MessagesStore, StoreEvent, StoreOptions};
pub use transport::{ConnectionStatus, DownloadProgress, Transport, TransportError, TransportEvent};
