use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use crate::findmy::{FriendLocation, MapSnapshotRequest};
use crate::model::{
    Chat, Contact, FocusStatus, Handle, MacMark, Message, Millis, ScheduledMessage, ServerFeatures, ServerInfo,
    ServerMarks, Service, TapbackKind,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ConnectionStatus {
    #[default]
    Connecting,
    Online,
    Offline,
}

/// The server answers a send once the message shows up in chat.db, and waits two
/// minutes for a text and twenty for an attachment. Giving up before it does
/// would report, or repeat, a send that is still under way.
pub const SEND_TEXT_TIMEOUT: Duration = Duration::from_secs(2 * 60 + 15);
pub const SEND_ATTACHMENT_TIMEOUT: Duration = Duration::from_secs(21 * 60);

/// `Server` is a definite answer (a 4xx or 5xx envelope) and is never retried.
/// `Queued` is the answer to a repeat of a send the server is still working on.
/// `Unsent` is a send of which no byte can have arrived: its one connection was never
/// made, there was nothing to send, or `looks_the_same` did not let it go.
/// `Unconfirmed` is the server's own word that nobody will find out whether the send arrived.
/// `Network` is anything else a request throws, a dropped socket, a timeout or a redirect:
/// it says nothing about whether the request got through.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TransportError {
    #[error("{message}")]
    Server { status: u16, message: String },
    #[error("{0}")]
    Queued(String),
    #[error("{0}")]
    Unsent(String),
    #[error("{0}")]
    Unconfirmed(String),
    #[error("{0}")]
    Network(String),
}

pub type TransportResult<T> = Result<T, TransportError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaceTimeStatus {
    Incoming,
    Ended,
}

/// A place in the event stream of a server that numbers its events. `epoch` names the journal
/// they are in: numbers from another one say nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamPoint {
    pub epoch: String,
    pub seq: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransportEvent {
    Connection {
        status: ConnectionStatus,
        error: Option<String>,
    },
    Server(ServerInfo),
    /// What the server can do from now on.
    Features(ServerFeatures),
    /// A new message. Reactions arrive here too, with `reaction` set.
    Message(Message),
    /// A new message on a stream that misses none, when it reached the Mac, and whether it came
    /// while this was not connected. Reactions arrive here too, for the news of them alone.
    Stored {
        message: Message,
        stored_at: Millis,
        replayed: bool,
    },
    /// A message from before that was edited, read, delivered or refused since.
    MessageChanged(Message),
    MessageRemoved {
        guid: String,
    },
    Chat(Chat),
    ChatRemoved {
        chat_guid: String,
    },
    /// The address book, each time the transport has read a new one.
    Contacts(Vec<Contact>),
    /// The picture of a group, which arrives after the chat does.
    ChatIcon {
        chat_guid: String,
        icon: String,
    },
    /// Every chat there is, in place of what is known. What happened before it was not told.
    Synced {
        chats: Vec<Chat>,
    },
    /// Every event up to here was told: the stream can go on from it after a relaunch.
    Reached(StreamPoint),
    /// All that happened while this was not connected was told.
    CaughtUp,
    /// What became of a send, as the call that sent it would have answered.
    Sent {
        temp_guid: String,
        outcome: TransportResult<Message>,
    },
    ScheduledChanged,
    /// Whether the Mac's own connection to Apple is up. Without it no message reaches the Mac.
    AppleLink {
        up: bool,
    },
    Typing {
        chat_guid: String,
        typing: bool,
    },
    Read {
        chat_guid: String,
        read: bool,
    },
    /// Everybody in Find My with a location, each time one of them changed.
    Locations(Vec<FriendLocation>),
    /// `can_answer` is false on the legacy `incoming-facetime` path, which only names the caller.
    FaceTime {
        call_uuid: String,
        status: FaceTimeStatus,
        from: Option<Handle>,
        can_answer: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub has_more: bool,
}

/// A place in the server's message table, whose rows are numbered in the order
/// the Mac stored them. iCloud stores a message long after its own date, so only
/// this order says what is new.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RowCursor {
    pub row: i64,
    /// The message at `row`, which tells the same table from one built anew.
    #[serde(default)]
    pub guid: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredMessage {
    pub row: i64,
    pub message: Message,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListChatsOptions {
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadMessagesOptions {
    pub limit: u32,
    /// Counts in, in whole milliseconds. chat.db dates are finer than that, so
    /// the rest of this same millisecond is left out: ask for the next one to have it all.
    pub before: Option<Millis>,
    /// How many of the newest to skip.
    pub offset: u32,
}

/// The most messages one page holds.
pub const PAGE_LIMIT: u32 = 1000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendTextOptions {
    pub reply_to: Option<String>,
    pub effect: Option<String>,
    pub subject: Option<String>,
    pub temp_guid: Option<String>,
}

/// The most a file to send can hold. iMessage itself takes 100 MB.
pub const UPLOAD_LIMIT: u64 = 250_000_000;

/// All of a file, so that whoever sends it has only the network left to wait for.
#[derive(Debug)]
pub struct Upload {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

impl Upload {
    pub async fn read(path: &Path) -> std::io::Result<Self> {
        let mut bytes = Vec::new();
        tokio::fs::File::open(path).await?.take(UPLOAD_LIMIT + 1).read_to_end(&mut bytes).await?;
        if bytes.len() as u64 > UPLOAD_LIMIT {
            return Err(std::io::Error::other(format!("the file is larger than {} MB", UPLOAD_LIMIT / 1_000_000)));
        }
        Ok(Self { path: path.to_owned(), bytes })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendAttachmentOptions {
    pub name: Option<String>,
    pub is_audio: bool,
    pub temp_guid: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AttachmentFilter {
    Image,
    Video,
    File,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchFilters {
    pub chat_guid: Option<String>,
    /// From an `in:` filter. Some(empty) (no chat matched) returns nothing, unlike None.
    pub chat_guids: Option<Vec<String>>,
    pub limit: Option<u32>,
    /// Exclusive lower bound.
    pub after: Option<Millis>,
    /// Inclusive upper bound.
    pub before: Option<Millis>,
    pub from_me: bool,
    /// Addresses, already resolved from a `from:` filter's name or address.
    pub senders: Vec<String>,
    pub attachments: Option<AttachmentFilter>,
    pub links: bool,
}

/// How far the download of an attachment is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadProgress {
    pub received: u64,
    /// None when the server did not say.
    pub total: Option<u64>,
}

impl DownloadProgress {
    /// From 0 to 1.
    pub fn fraction(self) -> Option<f32> {
        let total = self.total.filter(|total| *total > 0)?;
        Some((self.received as f64 / total as f64).min(1.) as f32)
    }
}

/// Told how far a download is a few times a second, and None once it is over, whether it worked or
/// not. For a file that is here already that None is all.
pub type OnProgress = std::sync::Arc<dyn Fn(Option<DownloadProgress>) + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttachmentPathOptions {
    pub name: Option<String>,
    pub mime: Option<String>,
    pub sticker: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReactOptions {
    pub emoji: Option<String>,
    pub remove: bool,
    pub part_index: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditOptions {
    pub part_index: Option<u32>,
    pub backwards_compat_text: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    BlueBubbles,
    Petrel,
    Demo,
}

pub(crate) const MAC_OTHER: &str = "this looks like another Mac or Apple Account";
pub(crate) const MAC_SILENT: &str = "the Mac does not say which Apple Account it uses";
pub(crate) const MAC_UNKNOWN: &str = "nothing says which Mac and Apple Account it was meant for";

/// Leave to change one thing on the Mac: the server was asked, and looked like the one it was
/// meant for. Only `looks_the_same` gives it, and every call of `Transport` that changes
/// something takes one, so none can skip the question. Typing takes none: it leaves nothing
/// behind, and its end goes over the socket that is open already.
#[derive(Debug)]
pub struct Cleared(());

#[cfg(test)]
impl Cleared {
    pub(crate) fn unchecked() -> Self {
        Self(())
    }
}

/// A best effort to notice another Mac or account behind the address: asks the server what it
/// looks like and compares that with the one something was `meant` for. A pinned certificate
/// settles which Mac it is. Where there is none nothing on the connection tells, and it goes by the table. It can miss one that looks the same (`ServerMarks`), or that
/// takes over between this answer and the request. `heard` gets what the server says about itself.
pub async fn looks_the_same(
    transport: &dyn Transport,
    meant: Option<&ServerMarks>,
    heard: impl FnOnce(ServerInfo),
) -> TransportResult<Cleared> {
    let refused = |why: &str| Err(TransportError::Unsent(why.to_owned()));
    let Some(meant) = meant else { return refused(MAC_UNKNOWN) };
    let same_mac = async {
        match (&meant.mac, transport.table()) {
            (MacMark::Row { row, guid }, Some(table)) => Ok(table.guid_at(*row).await?.as_ref() == Some(guid)),
            (MacMark::Certificate { certificate }, _) => Ok(transport.certificate() == Some(certificate)),
            (MacMark::Row { .. }, None) => Ok(false),
        }
    };
    let (info, same_mac) = tokio::try_join!(transport.server_info(), same_mac)
        .map_err(|error| TransportError::Unsent(error.to_string()))?;
    let account = info.account().cloned();
    heard(info);
    match account {
        Some(account) if account == meant.account && same_mac => Ok(Cleared(())),
        Some(_) => refused(MAC_OTHER),
        None => refused(MAC_SILENT),
    }
}

/// The server's message table, for a server whose event stream leaves things out: what it
/// missed is found by asking for the rows.
#[async_trait]
pub trait MessageTable: Send + Sync {
    /// The guid of the message at `row` of the table, None when there is none. Asked on a new
    /// connection, like `latest_row`.
    async fn guid_at(&self, row: i64) -> TransportResult<Option<String>>;
    /// The end of the message table.
    async fn latest_row(&self) -> TransportResult<RowCursor>;
    /// How many messages were stored after `cursor`, or None when the table it came from is gone.
    async fn rows_since(&self, cursor: &RowCursor) -> TransportResult<Option<u64>>;
    /// The messages in the rows after `after`, up to and including `through`, in row order.
    async fn load_rows(&self, after: i64, through: i64) -> TransportResult<Vec<StoredMessage>>;
    /// Messages read, delivered, edited or unsent after `since`, up to and including `until`.
    async fn changed_messages(
        &self,
        since: Millis,
        until: Option<Millis>,
        limit: u32,
        offset: u32,
    ) -> TransportResult<Page<Message>>;
}

#[async_trait]
pub trait Transport: Send + Sync + 'static {
    fn kind(&self) -> TransportKind;

    /// None for a server whose stream goes on from a `StreamPoint` and leaves nothing out. Its
    /// messages also come with all of their reactions, so none on a message means there are none.
    fn table(&self) -> Option<&dyn MessageTable>;

    /// The SHA-256 of the one certificate this talks to, where a server is known by that.
    fn certificate(&self) -> Option<&str> {
        None
    }

    /// Where the first stream goes on from. Called before `connect`.
    fn resume_from(&self, _point: StreamPoint) {}

    /// Resolves once the server answered and the event stream is open. Fails on the first error; the store retries.
    async fn connect(&self) -> TransportResult<ServerInfo>;
    async fn disconnect(&self);
    /// What the server says about itself, asked now, and on a new connection unless every
    /// connection is checked for whose it is: what comes next can go over a new one too.
    async fn server_info(&self) -> TransportResult<ServerInfo>;
    /// Every event from now on. The store is the only subscriber in practice; each call gets its own receiver.
    fn subscribe(&self) -> mpsc::UnboundedReceiver<TransportEvent>;
    /// Last known address book, so names resolve before the server's own list arrives.
    fn seed_contacts(&self, contacts: &[Contact]);

    async fn list_chats(&self, options: ListChatsOptions) -> TransportResult<Page<Chat>>;
    async fn get_chat(&self, chat_guid: &str) -> TransportResult<Chat>;
    async fn load_messages(&self, chat_guid: &str, options: LoadMessagesOptions) -> TransportResult<Page<Message>>;
    /// The messages with these guids, in no order; one the Mac no longer has is left out.
    async fn messages_by_guid(&self, guids: &[String]) -> TransportResult<Vec<Message>>;
    async fn search_messages(&self, query: &str, filters: &SearchFilters) -> TransportResult<Vec<Message>>;
    async fn list_contacts(&self) -> TransportResult<Vec<Contact>>;
    /// Asks whether the address book changed since it was last read, and emits `Contacts` when it did.
    async fn refresh_contacts(&self) -> TransportResult<()>;

    async fn send_text(
        &self,
        cleared: Cleared,
        chat_guid: &str,
        text: &str,
        options: SendTextOptions,
    ) -> TransportResult<Message>;
    /// Opens the file, and makes a smaller one first where the server would refuse it. Sends
    /// nothing, and can take as long as the disk does.
    async fn prepare_attachment(&self, path: &Path) -> TransportResult<Upload>;
    async fn send_attachment(
        &self,
        cleared: Cleared,
        chat_guid: &str,
        upload: Upload,
        options: SendAttachmentOptions,
    ) -> TransportResult<Message>;
    /// What became of a send whose answer was lost, told the way that answer would have been:
    /// `Queued` is one that is not over, and `Network` that nobody could say. `epoch` is the journal
    /// it was written for, and `written` when. A server that does not keep track of its sends never knows.
    async fn send_outcome(&self, _temp_guid: &str, _epoch: Option<&str>, _written: Millis) -> TransportResult<Message> {
        Err(TransportError::Network("the server does not keep track of its sends".into()))
    }
    /// Downloads into the attachment cache when needed and returns the shared local path.
    /// A second call for a file that is on its way joins the first, and only the first one's `progress` is told.
    async fn attachment_path(
        &self,
        attachment_guid: &str,
        options: AttachmentPathOptions,
        progress: OnProgress,
    ) -> TransportResult<PathBuf>;

    async fn create_chat(
        &self,
        cleared: Cleared,
        addresses: &[String],
        first_message: &str,
        service: Option<Service>,
    ) -> TransportResult<Chat>;
    async fn mark_read(&self, cleared: Cleared, chat_guid: &str) -> TransportResult<()>;
    async fn delete_chat(&self, cleared: Cleared, chat_guid: &str) -> TransportResult<()>;

    /// The server holds the message and sends it once `send_at` passes; the client does no waiting.
    async fn schedule_text(
        &self,
        cleared: Cleared,
        chat_guid: &str,
        text: &str,
        send_at: Millis,
    ) -> TransportResult<ScheduledMessage>;
    async fn list_scheduled(&self) -> TransportResult<Vec<ScheduledMessage>>;
    async fn cancel_scheduled(&self, cleared: Cleared, id: &str) -> TransportResult<()>;

    // Everything below needs the private API (SIP disabled, helper connected).
    async fn react(
        &self,
        cleared: Cleared,
        chat_guid: &str,
        message_guid: &str,
        kind: TapbackKind,
        options: ReactOptions,
    ) -> TransportResult<()>;
    async fn set_typing(&self, chat_guid: &str, typing: bool) -> TransportResult<()>;
    async fn mark_unread(&self, cleared: Cleared, chat_guid: &str) -> TransportResult<()>;
    async fn edit_message(
        &self,
        cleared: Cleared,
        chat_guid: &str,
        message_guid: &str,
        text: &str,
        options: EditOptions,
    ) -> TransportResult<Message>;
    async fn unsend_message(
        &self,
        cleared: Cleared,
        chat_guid: &str,
        message_guid: &str,
        part_index: Option<u32>,
    ) -> TransportResult<()>;
    async fn rename_group(&self, cleared: Cleared, chat_guid: &str, name: &str) -> TransportResult<()>;
    async fn add_participant(&self, cleared: Cleared, chat_guid: &str, address: &str) -> TransportResult<()>;
    async fn remove_participant(&self, cleared: Cleared, chat_guid: &str, address: &str) -> TransportResult<()>;
    async fn leave_group(&self, cleared: Cleared, chat_guid: &str) -> TransportResult<()>;
    async fn set_group_icon(&self, cleared: Cleared, chat_guid: &str, path: &Path) -> TransportResult<()>;
    /// Everybody in Find My with a location, from a server with `Capabilities::find_my`, and None while it
    /// is still finding out. For a while after this it tells what changes with `TransportEvent::Locations`.
    async fn locations(&self) -> TransportResult<Option<Vec<FriendLocation>>> {
        Err(TransportError::Network("the server does not know Find My".into()))
    }
    /// The PNG of a map, from such a server.
    async fn map_snapshot(&self, _request: &MapSnapshotRequest) -> TransportResult<Vec<u8>> {
        Err(TransportError::Network("the server draws no maps".into()))
    }
    /// Whether a Focus is silencing the person at `address`. Only shared with people they allow.
    async fn focus_status(&self, address: &str) -> TransportResult<FocusStatus>;
    /// Breaks a Focus for one message I sent: the "Notify Anyway" button.
    async fn notify_silenced(&self, cleared: Cleared, chat_guid: &str, message_guid: &str) -> TransportResult<()>;
    /// Creates a FaceTime Link on the Mac and returns it.
    async fn create_facetime_link(&self, cleared: Cleared) -> TransportResult<String>;
    /// Answers a ringing call on the Mac and returns a link that joins it from a browser.
    async fn answer_facetime(&self, cleared: Cleared, call_uuid: &str) -> TransportResult<String>;
    async fn leave_facetime(&self, cleared: Cleared, call_uuid: &str) -> TransportResult<()>;
}
