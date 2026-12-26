//! The public API of `MessagesStore`.
//!
//! Threading: the store lives on the tokio runtime the desktop app creates at
//! startup. Every network call, timer, cache write and JSON parse runs there.
//! The GPUI foreground thread only takes the read lock for the length of a
//! render and calls the synchronous methods (`set_draft`, `set_replying_to`,
//! ...), which mutate in memory and hand any I/O to `spawn`.
//!
//! Change notification: every mutation records the `StoreEvent`s it caused and
//! sends them on a broadcast channel after the write lock is released. A batch
//! (a page of messages, a reconcile pass) coalesces duplicates and sends once.
//! A receiver that lags gets `RecvError::Lagged` and must treat it as "everything
//! changed". tokio's sync channels are executor-agnostic, so a GPUI foreground
//! task can await `recv()` directly.

use std::cmp::Ordering as CmpOrdering;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::{Mutex, RwLock, RwLockReadGuard};
use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio::task::AbortHandle;
use tokio::time::MissedTickBehavior;

use crate::agent::{AgentConfig, AgentError, ChatPrefs, MacAgentClient, SharedPrefs, is_pinned};
use crate::attachments::may_be_converted;
use crate::cache::{CachedState, Snapshot, StateCache, snapshot_for_cache};
use crate::contacts::ContactIndex;
use crate::conversations::{
    Grouping, conversation_chats, conversation_guid, conversation_handles, conversation_has_older,
    conversation_members, conversation_messages, focus_key, group_chats,
};
use crate::findmy::{FriendLocation, normalize_address};
use crate::gifs::{Gif, GifFavorite, merge_gif_favorites};
use crate::locks::{InnerMutex, InnerRwLock, Outer};
use crate::model::{
    Attachment, Capabilities, Chat, Contact, FocusStatus, Handle, MacMark, Message, Millis, ScheduledMessage,
    ServerInfo, ServerMarks, Service, Tapback, TapbackKind, capabilities_for, handle_name, takes_reaction,
    tapback_glyph,
};
use crate::new_message::{Keeper, NewMessage, NotStarted};
use crate::private::{scrub, tag};
use crate::transport::{
    AttachmentPathOptions, Cleared, ConnectionStatus, DownloadProgress, EditOptions, FaceTimeStatus, ListChatsOptions,
    LoadMessagesOptions, OnProgress, Page, ReactOptions, RowCursor, SEND_ATTACHMENT_TIMEOUT, SEND_TEXT_TIMEOUT,
    SendAttachmentOptions, SendTextOptions, StoredMessage, StreamPoint, Transport, TransportError, TransportEvent,
    TransportKind, TransportResult, Upload,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaceTimeCallStatus {
    Incoming,
    Answering,
    Ready,
    Failed,
    Ended,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FaceTimeCall {
    pub call_uuid: String,
    /// Display name of the caller, already resolved.
    pub from: Option<String>,
    pub status: FaceTimeCallStatus,
    pub can_answer: bool,
    pub link: Option<String>,
    pub error: Option<String>,
}

/// `Off` when no Mac agent is configured; `Unavailable` once a fetch has failed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FindMyState {
    #[default]
    Off,
    Unavailable,
    Ok,
}

/// Every field the UI needs to render. Chats and messages are `Arc` so a view can
/// keep what it rendered and compare by pointer: an unchanged row keeps its Arc.
#[derive(Clone, Debug)]
pub struct AppState {
    pub status: ConnectionStatus,
    /// Why the last connection attempt failed while `status` is not Online; while
    /// Online, that the last few reconcile passes failed, cleared by the next that completes.
    pub connection_error: Option<String>,
    /// A failed action worth a toast. Connection trouble stays in `connection_error`.
    pub error: Option<String>,
    pub server: Option<ServerInfo>,
    pub capabilities: Capabilities,
    /// Pinned first, then by `last_activity` descending.
    pub chats: Vec<Arc<Chat>>,
    /// Visible rows per chat guid, ascending by date. Reactions are folded into `tapbacks`.
    pub messages: HashMap<String, Vec<Arc<Message>>>,
    /// Absent means the chat was never paged, which `select_chat` and `warm_threads` rely on.
    pub reach: HashMap<String, Reach>,
    pub loading: HashSet<String>,
    pub typing: HashSet<String>,
    /// How far the attachments on their way are, by attachment guid. Gone once one is here, or failed.
    pub downloads: HashMap<String, DownloadProgress>,
    pub selected_chat: Option<String>,
    pub drafts: HashMap<String, String>,
    pub contacts: Arc<Vec<Contact>>,
    pub scheduled: Vec<ScheduledMessage>,
    /// Guid of the message being replied to in the composer, per chat.
    pub replying_to: HashMap<String, String>,
    /// Guid of the message being edited in the composer, per chat.
    pub editing: HashMap<String, String>,
    pub facetime: Option<FaceTimeCall>,
    pub last_sync_at: Millis,
    /// The newest row of the server's message table the threads here account
    /// for. A paged thread holds everything from its oldest row up to it.
    pub cursor: Option<RowCursor>,
    /// The last event the state here accounts for, on a server whose stream goes on from there.
    pub stream: Option<StreamPoint>,
    /// Find My friend locations, keyed by `normalize_address`.
    pub locations: HashMap<String, FriendLocation>,
    /// When one of those locations last changed, not when they were last read.
    pub locations_updated_at: Millis,
    pub find_my: FindMyState,
    /// Conversation currently paging its history for an export.
    pub exporting_chat: Option<String>,
    /// Keyed by gif id, synced through the Mac agent like chat prefs.
    pub gif_favorites: HashMap<String, GifFavorite>,
    /// How often each emoji was reacted with, by glyph.
    pub reaction_counts: HashMap<String, u32>,
    /// Who is on a Focus, keyed by `focus_key`.
    pub focus: HashMap<String, FocusStatus>,
    /// Recomputed whenever `chats` or `contacts` change.
    pub grouping: Grouping,
}

/// How far back a paged thread holds what the server has. Paging goes on from
/// here and not from the oldest row on screen: a send from long ago can stand far in front of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    Whole,
    /// Everything from this date on, and there is more before it.
    From(Millis),
}

impl Reach {
    pub fn holds(self, date: Millis) -> bool {
        match self {
            Reach::Whole => true,
            Reach::From(oldest) => date >= oldest,
        }
    }
}

impl AppState {
    pub fn new(gif_favorites: HashMap<String, GifFavorite>) -> Self {
        Self {
            status: ConnectionStatus::Connecting,
            connection_error: None,
            error: None,
            server: None,
            capabilities: capabilities_for(None),
            chats: Vec::new(),
            messages: HashMap::new(),
            reach: HashMap::new(),
            loading: HashSet::new(),
            typing: HashSet::new(),
            downloads: HashMap::new(),
            selected_chat: None,
            drafts: HashMap::new(),
            contacts: Arc::new(Vec::new()),
            scheduled: Vec::new(),
            replying_to: HashMap::new(),
            editing: HashMap::new(),
            facetime: None,
            last_sync_at: now_ms(),
            cursor: None,
            stream: None,
            locations: HashMap::new(),
            locations_updated_at: 0,
            find_my: FindMyState::Off,
            exporting_chat: None,
            gif_favorites,
            reaction_counts: HashMap::new(),
            focus: HashMap::new(),
            grouping: Grouping::default(),
        }
    }

    /// What to say to somebody who asks for a feature that is off, by the name the settings have.
    pub fn off_message(&self, name: &str) -> String {
        let why = self.server.as_ref().and_then(|server| server.features.as_ref()?.why_off(name));
        why.map_or_else(|| format!("{name}: off on the Mac"), |why| format!("{name}: {why}"))
    }

    /// The chat row with this exact guid (not resolved to its primary).
    pub fn chat(&self, guid: &str) -> Option<&Arc<Chat>> {
        self.chats.iter().find(|chat| chat.guid == guid)
    }

    /// A message in front of the rows its thread holds, where paging back will find it.
    fn before_window(&self, message: &Message) -> bool {
        message.reaction.is_none()
            && self.reach.get(&message.chat_guid).is_some_and(|reach| !reach.holds(message.date))
            && self.find_message(&message.chat_guid, &message.guid).is_none()
    }

    /// Looks through every member of the conversation, so a guid from the merged thread resolves.
    pub fn find_message(&self, chat_guid: &str, message_guid: &str) -> Option<&Arc<Message>> {
        for member in conversation_members(&self.grouping, chat_guid) {
            if let Some(found) =
                self.messages.get(&member).and_then(|list| list.iter().find(|message| message.guid == message_guid))
            {
                return Some(found);
            }
        }
        None
    }
}

/// An incoming message or tapback worth a desktop notification. Only sent for unmuted chats.
#[derive(Clone, Debug, PartialEq)]
pub struct Incoming {
    pub chat: Arc<Chat>,
    pub message: Arc<Message>,
    /// The message a tapback landed on, when it is loaded.
    pub target: Option<Arc<Message>>,
}

/// What changed. Chat guids are the raw member guid; the UI maps them to the
/// conversation it shows with `conversation_guid`.
#[derive(Clone, Debug, PartialEq)]
pub enum StoreEvent {
    /// `status`, `connection_error`, `server` or `capabilities`.
    Connection,
    /// Membership or order of `chats`, or `grouping`: the sidebar re-splices its list.
    ChatList,
    /// One chat row changed in place: unread, pinned, muted, read receipts, last message, name, participants, icon.
    Chat(String),
    /// Rows of this chat were added, removed or reordered, or `reach` / `loading` changed.
    Thread(String),
    /// One message changed in place without moving: tapbacks, local path, measured size, receipts, edit, unsend, error.
    Message {
        chat_guid: String,
        message_guid: String,
    },
    Typing(String),
    /// `downloads` for the attachment with this guid.
    Download(String),
    Selection,
    Draft(String),
    /// `replying_to` or `editing` for this chat.
    ComposerMode(String),
    Contacts,
    Scheduled,
    FaceTime,
    Locations,
    Focus,
    /// `error` set or cleared.
    Error,
    Exporting,
    GifFavorites,
    Incoming(Incoming),
}

impl StoreEvent {
    /// Whether the change reaches what `snapshot_for_cache` writes.
    fn cacheable(&self) -> bool {
        matches!(
            self,
            StoreEvent::ChatList
                | StoreEvent::Chat(_)
                | StoreEvent::Thread(_)
                | StoreEvent::Message { .. }
                | StoreEvent::Selection
                | StoreEvent::Contacts
        )
    }
}

pub type PrefsCallback = Arc<dyn Fn(&HashMap<String, ChatPrefs>) + Send + Sync>;
pub type GifFavoritesCallback = Arc<dyn Fn(&HashMap<String, GifFavorite>) + Send + Sync>;
pub type ReactionCountsCallback = Arc<dyn Fn(&HashMap<String, u32>) + Send + Sync>;

#[derive(Clone, Default)]
pub struct StoreOptions {
    pub prefs: HashMap<String, ChatPrefs>,
    /// Called on the runtime thread; the desktop app writes `chats` into config.json.
    pub on_prefs_change: Option<PrefsCallback>,
    pub gif_favorites: HashMap<String, GifFavorite>,
    pub on_gif_favorites_change: Option<GifFavoritesCallback>,
    pub reaction_counts: HashMap<String, u32>,
    pub on_reaction_counts_change: Option<ReactionCountsCallback>,
    /// Default 50.
    pub page_size: Option<u32>,
    /// Default 30 000. 0 turns the reconcile timer and the Focus poll off.
    pub reconcile_every_ms: Option<u64>,
    /// How many recent chats the background pass keeps paged. Default 40; 0 turns warming off.
    pub warm_chats: Option<usize>,
    /// Omit to leave Find My and prefs sync off.
    pub agent: Option<AgentConfig>,
    /// Last known state, painted before the server answers and kept current afterwards.
    pub cache: Option<Arc<StateCache>>,
    /// The store this one takes over from. It has stopped, its last send and its
    /// last cache write included, before this one reads the cache.
    pub after: Option<MessagesStore>,
}

/// Cheap to clone; every clone is the same store.
#[derive(Clone)]
pub struct MessagesStore {
    inner: Arc<Inner>,
}

struct Inner {
    transport: Arc<dyn Transport>,
    runtime: tokio::runtime::Handle,
    state: Outer<AppState>,
    events: broadcast::Sender<StoreEvent>,
    options: StoreOptions,
    /// Replaced by `set_agent`. Nothing else is taken while it is held.
    agent: RwLock<Option<MacAgentClient>>,
    after: Mutex<Option<MessagesStore>>,
    /// Held while the store starts and while it stops.
    lifecycle: tokio::sync::Mutex<()>,
    /// The cache was read, so writing it loses nothing.
    restored: AtomicBool,
    /// Internal state not exposed to views: prefs, pending reactions,
    /// typing timers, forced-unread set, draft sync timers, outbox, focus
    /// check times, Find My stream handle, batch depth. Never held across an await.
    private: InnerMutex<Private>,
    /// `contacts` by address, rebuilt only when they change, so regrouping
    /// after a message does not walk the whole address book.
    directory: InnerRwLock<Arc<ContactIndex>>,
    stopped: AtomicBool,
    /// Cuts every `pause` short: `stop` and a reconnect.
    wake: Notify,
    /// The outbox or the connection is not what it was when `flush_outbox` began to wait.
    outbox_changed: Notify,
    /// `flush_outbox` returned.
    outbox_rests: Notify,
    /// Where the message of New Message is until its conversation has it. None without a cache.
    new_message: Option<Keeper>,
    /// How many conversations are being started, and changes to the message that is kept for one.
    starting: watch::Sender<usize>,
    me: Weak<Inner>,
}

/// Held for as long as something in `Inner::starting` runs.
struct Starting(Arc<Inner>);

impl Starting {
    fn begin(inner: &Arc<Inner>) -> Self {
        inner.starting.send_modify(|count| *count += 1);
        Self(inner.clone())
    }
}

impl Drop for Starting {
    fn drop(&mut self) {
        self.0.starting.send_modify(|count| *count -= 1);
    }
}

/// Time between reconnects to the Find My stream starts at one second and doubles to this.
/// How long after the last click, scroll or keystroke in a thread it still counts as being read.
const ENGAGED_FOR: Duration = Duration::from_secs(60);

const LOCATIONS_STREAM_RETRY_MAX_MS: u64 = 30_000;
/// The fallback behind the push stream: an agent that cannot stream, or one whose stream is down.
const LOCATIONS_POLL_MS: u64 = 60_000;
const LOCATIONS_MIN_INTERVAL_MS: Millis = 20_000;
/// How often the open conversation re-asks whether the other person is on a Focus.
const FOCUS_POLL_MS: u64 = 60_000;
/// An answer about the open conversation younger than this is reused rather than asked for again.
const FOCUS_TTL_MS: u64 = 45_000;
/// The background pass is only feeding the sidebar, so it settles for a much older answer.
const FOCUS_WARM_TTL_MS: u64 = 10 * 60_000;
const FOCUS_CHATS: usize = 15;
/// Each background Focus check is a round trip through the helper.
const FOCUS_GAP_MS: u64 = 150;
const PAGE: u32 = 50;
/// Messages read again by guid in one request, and in one pass.
const PENDING_BATCH: usize = 25;
const PENDING_BUDGET: usize = 100;
/// How long a message that came back without its attachment is left alone: this at
/// first, and twice as long every time after that.
const PENDING_WAIT: Duration = Duration::from_secs(60);
const PENDING_WAIT_MAX: Duration = Duration::from_secs(6 * 3600);
/// Rows kept for a conversation once it is not the open one, the same depth the cache keeps on disk.
const KEEP_MESSAGES: usize = 100;
/// The server is slow per message once attributedBody is requested, and one big request can hang it for minutes.
const SWEEP_PAGE: u32 = 10;
/// BlueBubbles announces no row that reached chat.db more than 30 s after its date,
/// and messages come in that late whenever the Mac's push connection was down.
const CATCH_UP_EVERY_MS: u64 = 5_000;
/// Further behind than this, paging the threads again is cheaper than walking the rows.
const REPAGE_ROWS: u64 = 500;
/// Receipts and edits are looked up by the Mac's clock, which this one can run ahead of.
const CLOCK_SLACK_MS: Millis = 2 * 60_000;
/// A message a pass finds before the socket delivers it is still news when it is this young.
const NEWS_MS: Millis = 2 * 60_000;
/// A stream that misses nothing tells of a message whatever its date. Older than this, it is
/// taken for history that iCloud is still bringing in, unless it is the newest of its chat.
const LATE_NEWS_MS: Millis = 24 * 3_600_000;
/// What came in while this was not connected is still news when it reached the Mac this recently.
const MISSED_NEWS_MS: Millis = 15 * 60_000;
const ANNOUNCED: usize = 500;
const WARM_CHATS: usize = 40;
/// Gap between background pages, so warming never crowds out a send or an open thread.
const WARM_GAP_MS: u64 = 400;
/// A thread thinner than this is topped up in the background; the sweep leaves a chat holding two rows.
const WARM_MESSAGES: usize = 20;
/// Fewer chats get their media than get paged: the files are the expensive part.
const WARM_MEDIA_CHATS: usize = 15;
const WARM_MEDIA_MESSAGES: usize = 12;
const WARM_MEDIA_GAP_MS: u64 = 150;
const TYPING_IDLE_MS: u64 = 3000;
/// Messages.app drops a typing bubble after about a minute if the other side never sends; so do we, in case the stop event is lost.
const TYPING_SHOWN_MAX_MS: u64 = 60_000;
const CONNECT_RETRY_MS: u64 = 2000;
const CONNECT_RETRY_MAX_MS: u64 = 30_000;
/// How long the disk, and a large GIF being made smaller, get to have an attachment ready. The rest of its chat waits as long.
const PREPARE_LIMIT: Duration = Duration::from_secs(2 * 60);
/// How often the deadline of a send whose fate is not known is looked at: a machine that slept has the wall clock move on alone.
const SEND_POLL: Duration = Duration::from_secs(10);
/// How long `stop` waits for the answer to a send that is on its way. Past it the
/// next store finds the send as one whose fate is not known.
const STOP_GRACE: Duration = Duration::from_secs(5);
const CACHE_UNREADABLE: &str =
    "What this computer had saved could not be read. Messages that were still waiting to be sent are lost.";
const DELETE_UNSENT: &str =
    "Not deleted: this conversation has a message that is not sent yet. Send it or delete it first.";
const DELETE_OFFLINE: &str = "Not deleted: there is no connection to the Mac.";
const DELETE_UNCONFIRMED: &str =
    "The Mac did not say whether it deleted this conversation. It stays here until the next update.";
const FILE_SLOW: &str = "the file took too long to read";
pub const SEND_UNCONFIRMED: &str = "Not confirmed. It may already have arrived.";
const SCHEDULE_UNCONFIRMED: &str = "Not confirmed. It may already be scheduled.";
const DRAFT_SYNC_DEBOUNCE_MS: u64 = 2000;
const EXPORT_MAX_MESSAGES: usize = 2000;
const CHAT_PAGE: u32 = 200;
const CHAT_LIMIT: u32 = 5000;
/// Passes in a row that have to fail before the footer says so; one is usually a request the server dropped.
const RECONCILE_FAILURES: u32 = 3;
const RECONCILE_FAILED: &str = "Could not refresh from the Mac.";
const APPLE_OFFLINE: &str = "The Mac lost its connection to Apple.";

/// Wall clock in epoch milliseconds. Tests read tokio's clock instead, so a
/// paused runtime moves `Date.now()` the way vitest's fake timers did.
#[cfg(not(test))]
pub(crate) fn now_ms() -> Millis {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
pub(crate) fn now_ms() -> Millis {
    use std::sync::OnceLock;
    static ANCHOR: OnceLock<(Millis, std::time::Instant)> = OnceLock::new();
    let (wall, base) = *ANCHOR.get_or_init(|| (chrono::Utc::now().timestamp_millis(), std::time::Instant::now()));
    let now = tokio::time::Instant::now().into_std();
    match now.checked_duration_since(base) {
        Some(ahead) => wall + ahead.as_millis() as Millis,
        None => wall - base.duration_since(now).as_millis() as Millis,
    }
}

/// The mime type a local file is sent with, from its extension.
pub(crate) fn mime_for_path(path: &Path) -> String {
    mime_guess::from_path(path)
        .first()
        .map(|mime| mime.essence_str().to_owned())
        .unwrap_or_else(|| crate::model::UNKNOWN_MIME.to_owned())
}

const TEMP_TAPBACK: &str = "temp-tapback-";

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_temp_guid() -> String {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
    // The server knows a send by this for good, and two computers can write in the same millisecond.
    format!("temp-{}-{n}-{:08x}", now_ms(), fastrand::u32(..))
}

/// How big a file of this kind the background pass will pull, matching what the
/// thread downloads the moment it comes into view. Anything else (a PDF, a zip)
/// waits for a click there, so it waits here too.
fn warm_budget(mime: &str) -> u64 {
    if mime.starts_with("video/") {
        60 * 1024 * 1024
    } else if mime.starts_with("image/") || mime.starts_with("audio/") {
        25 * 1024 * 1024
    } else {
        0
    }
}

/// Pinned first, then by last activity, newest first.
fn chat_order(a: &Chat, b: &Chat) -> CmpOrdering {
    b.pinned.cmp(&a.pinned).then(b.last_activity.cmp(&a.last_activity))
}

fn sort_chats(chats: &mut [Arc<Chat>]) {
    chats.sort_by(|a, b| chat_order(a, b));
}

fn insert_sorted(list: &mut Vec<Arc<Message>>, message: Arc<Message>) -> usize {
    let index = list.partition_point(|item| item.date <= message.date);
    list.insert(index, message);
    index
}

fn push_event(events: &mut Vec<StoreEvent>, event: StoreEvent) {
    if !events.contains(&event) {
        events.push(event);
    }
}

fn is_young(message: &Message) -> bool {
    now_ms() - message.date < NEWS_MS
}

/// Whether a message that came in as `arrival` is worth telling about. A page can
/// bring it in the second before the socket or the sweep does, so one this young
/// does not have to be a new row, nor, with the chat list ahead of a burst, the newest one.
fn is_news(private: &Private, message: &Message, arrival: Arrival, is_new: bool, newest: bool) -> bool {
    let read = message.date_read.is_some() || ((!arrival.told() || !is_new) && read_here(private, message));
    let timely = now_ms() - message.date < LATE_NEWS_MS || (is_new && newest);
    let recent = match arrival {
        Arrival::Local | Arrival::Changed | Arrival::History => false,
        Arrival::Socket => is_young(message) || (is_new && newest),
        Arrival::CatchUp => is_young(message),
        Arrival::Stored => timely,
        Arrival::Replayed { stored_at } => timely && now_ms() - stored_at < MISSED_NEWS_MS,
    };
    recent && !read && !message.from_me
}

fn read_here(private: &Private, message: &Message) -> bool {
    private.read_locally.get(&message.chat_guid).is_some_and(|read_at| message.date <= *read_at)
}

/// A message that came in now is read when its chat is in view, and otherwise is not covered by
/// what was read before, whatever its date.
fn note_read(private: &mut Private, message: &Message, in_view: bool) {
    if in_view {
        private.read_locally.insert(message.chat_guid.clone(), now_ms().max(message.date));
    } else if read_here(private, message) {
        private.read_locally.remove(&message.chat_guid);
    }
}

/// The row's own copy of the last message is richer (a downloaded path, a temp
/// guid), so it is compared by identity of the message, not by shape.
/// A chat read here stays read while the newest message the server shows is
/// no newer than that read.
fn read_here_covers(private: &Private, chat: &Chat) -> bool {
    private
        .read_locally
        .get(&chat.guid)
        .is_some_and(|read_at| chat.last_message.as_ref().is_none_or(|message| message.date <= *read_at))
}

fn same_chat(a: &Chat, b: &Chat) -> bool {
    let Chat {
        guid,
        identifier,
        group_id,
        service,
        is_group,
        display_name,
        icon,
        participants,
        pinned,
        muted,
        read_receipts,
        archived,
        unread,
        last_message,
        last_activity,
    } = a;
    guid == &b.guid
        && identifier == &b.identifier
        && group_id == &b.group_id
        && service == &b.service
        && is_group == &b.is_group
        && display_name == &b.display_name
        && icon == &b.icon
        && participants == &b.participants
        && pinned == &b.pinned
        && muted == &b.muted
        && read_receipts == &b.read_receipts
        && archived == &b.archived
        && unread == &b.unread
        && last_activity == &b.last_activity
        && last_message.as_ref().map(|m| (&m.guid, m.date)) == b.last_message.as_ref().map(|m| (&m.guid, m.date))
}

/// The server re-sends the pixel size chat.db holds, which ignores EXIF, so a
/// refresh of the open thread would flip a portrait photo back to a landscape
/// box and the row would visibly recrop. What the client read from the file
/// header wins, and so does a path it already has.
fn merge_attachments(existing: &[Attachment], incoming: &[Attachment]) -> Vec<Attachment> {
    incoming
        .iter()
        .map(|item| {
            let Some(previous) = existing.iter().find(|entry| entry.guid == item.guid) else {
                return item.clone();
            };
            let mut merged = item.clone();
            if merged.local_path.is_none() {
                merged.local_path = previous.local_path.clone();
            }
            if previous.measured {
                merged.width = previous.width;
                merged.height = previous.height;
                merged.measured = true;
            }
            merged
        })
        .collect()
}

/// One person holds one tapback per part of a message. A reaction replaces the author's
/// earlier one, and a copy the server sends again replaces itself by guid,
/// keeping the sender the first copy carried when the new one has none. Two
/// senders the server left blank are never the same person.
fn merge_tapback(existing: &[Tapback], entry: Tapback, removed: bool) -> Vec<Tapback> {
    let prior = existing.iter().find(|item| item.guid == entry.guid);
    let tapback = match prior.and_then(|prior| prior.sender.clone()) {
        Some(sender) if entry.sender.is_none() => Tapback { sender: Some(sender), ..entry },
        _ => entry,
    };
    let same_author = |item: &Tapback| {
        if item.from_me || tapback.from_me {
            item.from_me && tapback.from_me
        } else {
            match (&item.sender, &tapback.sender) {
                (Some(a), Some(b)) => a.address == b.address,
                _ => false,
            }
        }
    };
    let same = |item: &Tapback| item.guid == tapback.guid || (item.part == tapback.part && same_author(item));
    if removed {
        return existing
            .iter()
            .filter(|item| !(same(item) && item.kind == tapback.kind && item.emoji == tapback.emoji))
            .cloned()
            .collect();
    }
    let mut next: Vec<Tapback> = existing.iter().filter(|item| !same(item)).cloned().collect();
    next.push(tapback);
    next
}

/// The server's own list of the tapbacks on a message, with one of mine that is on its way there still in it.
fn settle_tapbacks(existing: &[Tapback], incoming: &[Tapback]) -> Vec<Tapback> {
    let mut next = incoming.to_vec();
    for mine in existing.iter().filter(|item| item.guid.starts_with(TEMP_TAPBACK)) {
        let same_place = |item: &Tapback| item.from_me && item.part == mine.part;
        if !next.iter().any(|item| same_place(item) && item.kind == mine.kind && item.emoji == mine.emoji) {
            next.retain(|item| !same_place(item));
            next.push(mine.clone());
        }
    }
    next
}

/// The copies `keeper` made that were sent, whose rows forget them here, and those still in the outbox.
fn copies_in(cached: &mut CachedState, keeper: &Keeper) -> (HashSet<PathBuf>, HashSet<PathBuf>) {
    let mut sent = HashSet::new();
    let copy = |file: &Attachment| file.local_path.as_ref().is_some_and(|path| keeper.owns(path));
    let mut forget = |row: &mut Message| {
        let copies = row.attachments.iter_mut().filter(|file| copy(file));
        sent.extend(copies.filter_map(|file| file.local_path.take()));
    };
    let has_copy = |row: &Message| row.attachments.iter().any(copy);
    let rows = cached.messages.values_mut().flatten();
    rows.filter(|row| has_copy(row)).for_each(|row| forget(Arc::make_mut(row)));
    let chats = cached.chats.iter_mut().filter(|chat| chat.last_message.as_ref().is_some_and(has_copy));
    chats.for_each(|chat| Arc::make_mut(chat).last_message.iter_mut().for_each(&mut forget));
    let queued = cached.outbox.iter().filter_map(|item| match &item.send {
        Outgoing::Attachment { path, .. } => Some(path.clone()),
        Outgoing::Text { .. } => None,
    });
    (sent, queued.collect())
}

/// A send that waits here is newer than what the server has to say about its chat.
fn keep_unsent(existing: &Chat, fresh: &mut Chat) {
    if let Some(unsent) = existing.last_message.as_ref().filter(|last| last.local() && last.date >= fresh.last_activity)
    {
        fresh.last_activity = unsent.date;
        fresh.last_message = Some(unsent.clone());
    }
}

#[derive(Clone)]
struct PendingReaction {
    guid: String,
    kind: TapbackKind,
    emoji: Option<String>,
    removed: bool,
    from_me: bool,
    sender: Option<Handle>,
    part: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub(crate) enum Outgoing {
    Text { text: String, reply_to: Option<String>, effect: Option<String> },
    Attachment { path: PathBuf, name: String },
}

impl Outgoing {
    /// How long the server can be at it before it gives up.
    fn patience(&self) -> Duration {
        match self {
            Outgoing::Text { .. } => SEND_TEXT_TIMEOUT,
            Outgoing::Attachment { .. } => SEND_ATTACHMENT_TIMEOUT,
        }
    }
}

/// Where a send stands. It is confirmed, and leaves the outbox, only when the
/// server names it: in its answer, or by our temp guid on the message. A message
/// that merely says the same can be another device's and a thread without it can
/// be one the Mac has yet to write to, so neither says anything.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
enum SendState {
    /// It never left.
    Queued,
    /// The server may have it, so it is never sent again from here. On disk before the request leaves.
    Attempted {
        /// When the server has given up on it too, on this clock. 0 when nobody wrote it down.
        #[serde(default)]
        deadline: Millis,
    },
    /// Its time is up and nothing said what became of it. Only the user sends it again.
    Unconfirmed,
    /// Refused, or never able to leave.
    Failed {
        error: String,
        #[serde(default = "yes")]
        attempted: bool,
    },
}

fn yes() -> bool {
    true
}

/// Whether a request that ended this way can have done what it asked.
fn may_have_arrived(error: &TransportError) -> bool {
    matches!(error, TransportError::Queued(_) | TransportError::Network(_) | TransportError::Unconfirmed(_))
}

impl SendState {
    /// Builds before this enum did not write down what they had tried.
    fn untold() -> Self {
        SendState::Attempted { deadline: 0 }
    }

    fn over(&self) -> bool {
        matches!(self, SendState::Unconfirmed | SendState::Failed { .. })
    }

    fn never_left(why: impl std::fmt::Display) -> Self {
        SendState::Failed { error: format!("Not sent: {why}"), attempted: false }
    }

    fn unsaved(error: &std::io::Error) -> Self {
        Self::never_left(format_args!("the message could not be saved first ({error})"))
    }

    /// What the row says under a send that is over.
    fn error(&self) -> Option<String> {
        match self {
            SendState::Unconfirmed => Some(SEND_UNCONFIRMED.to_owned()),
            SendState::Failed { error, .. } => Some(error.clone()),
            _ => None,
        }
    }
}

/// A send that is not confirmed. Sends go out one at a time, in order within their
/// chat, and wait for the connection to come back. The queue is part of the state
/// cache and on disk as soon as it changes. What happens to an item in which state
/// is the table in CLAUDE.md.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OutboxItem {
    chat_guid: String,
    temp_guid: String,
    optimistic: Message,
    send: Outgoing,
    #[serde(default = "SendState::untold")]
    state: SendState,
    /// What the server it was written for looked like. Without this it is never sent.
    #[serde(default)]
    marks: Option<ServerMarks>,
    /// The journal of the server when it was attempted. Only that one can say that it never got it.
    #[serde(default)]
    epoch: Option<String>,
    /// Written down as attempted and still being checked: no request exists yet. Not on disk, where it can only be found after a crash.
    #[serde(skip)]
    writing: bool,
    /// Tried again, and the server is being asked what it looks like now.
    #[serde(skip)]
    rebinding: bool,
    /// The user deleted it, and that is being written down. It is on screen until it is.
    #[serde(skip)]
    discarded: bool,
}

impl OutboxItem {
    /// Whether the server may know of it. What names one it cannot know is about another message.
    fn confirmable(&self) -> bool {
        !self.writing && !matches!(self.state, SendState::Queued | SendState::Failed { attempted: false, .. })
    }

    /// Nobody wrote the deadline down, or the clock was turned back since.
    fn clamp_deadline(&mut self, now: Millis) {
        if let SendState::Attempted { deadline } = &mut self.state {
            let latest = now + self.send.patience().as_millis() as Millis;
            if *deadline == 0 || *deadline > latest {
                *deadline = latest;
            }
        }
    }

    fn row(&self) -> Message {
        Message {
            error: self.state.error(),
            unconfirmed: self.state == SendState::Unconfirmed,
            ..self.optimistic.clone()
        }
    }

    /// The chat it was written in, as far as its guid tells: `iMessage;-;address`, with a `+` for a group.
    fn chat(&self) -> Chat {
        let row = self.row();
        let identifier = self.chat_guid.rsplit(';').next().unwrap_or_default().to_owned();
        let is_group = self.chat_guid.contains(";+;");
        let person = Handle { address: identifier.clone(), service: row.service, name: None, avatar: None };
        Chat {
            guid: self.chat_guid.clone(),
            identifier,
            service: row.service,
            is_group,
            participants: if is_group { Vec::new() } else { vec![person] },
            last_activity: row.date,
            last_message: Some(row),
            ..Chat::default()
        }
    }
}

/// What `flush_outbox` does next.
enum Turn {
    /// Has its file read, beside the queue.
    Prepare(OutboxItem, PathBuf),
    Send(OutboxItem),
    /// Until something changes.
    Wait,
    Rest,
}

/// The file of a queued attachment, None as long as it is not read. Given up on when dropped.
struct Preparation {
    temp_guid: String,
    task: AbortHandle,
    upload: Option<Upload>,
}

impl Drop for Preparation {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A page of `chat_guid` on its way.
struct PageRequest<'a> {
    store: &'a MessagesStore,
    chat_guid: &'a str,
    /// How much the stream had told by then. The page has all of that.
    tells: usize,
}

impl<'a> PageRequest<'a> {
    fn new(store: &'a MessagesStore, chat_guid: &'a str) -> Self {
        let mut private = store.inner.private.lock();
        let paging = private.paging.entry(chat_guid.to_owned()).or_default();
        paging.pages += 1;
        Self { store, chat_guid, tells: paging.tells }
    }

    /// Before the page is asked for once more: the next one has what the stream told by now.
    fn renew(&mut self) {
        if let Some(paging) = self.store.inner.private.lock().paging.get(self.chat_guid) {
            self.tells = paging.tells;
        }
    }

    /// Puts a page asked for at `epoch` in its thread, whose rows and reach
    /// `settle` then brings in line, and with it what the sweep held back for it.
    /// All under one lock: the sweep finds the thread either before the page or after it.
    /// `behind` is the boundary a page of older rows was asked for from.
    /// False when the threads were reset in the meantime, or the thread was
    /// trimmed and no longer reaches back to that boundary.
    fn commit(
        &self,
        epoch: u64,
        page: Vec<Message>,
        behind: Option<Millis>,
        settle: impl FnOnce(&mut AppState) -> Reach,
    ) -> bool {
        let inner = &self.store.inner;
        let followups = inner.update(|state, events| {
            let reach = state.reach.get(self.chat_guid).copied();
            if inner.private.lock().paging_epoch != epoch
                || behind.is_some_and(|oldest| reach != Some(Reach::From(oldest)))
            {
                return None;
            }
            // The first page of a thread is what was said before anyone looked, and so is
            // a row that is here already: if it is news, the socket or the sweep says so.
            let history = behind.is_some() || reach.is_none();
            let mut followups: Vec<Followup> = Vec::with_capacity(page.len());
            let page: Vec<Message> = {
                let private = inner.private.lock();
                let told = |guid: &str| {
                    private
                        .paging
                        .get(self.chat_guid)
                        .and_then(|paging| paging.told.get(guid))
                        .is_some_and(|tell| *tell > self.tells)
                };
                page.into_iter().filter(|message| !told(&message.guid)).collect()
            };
            for message in page {
                let known = history || state.find_message(self.chat_guid, &message.guid).is_some();
                followups.push(inner.apply_message(
                    state,
                    events,
                    message,
                    if known { Arrival::History } else { Arrival::CatchUp },
                ));
            }
            let rows = |state: &AppState| state.messages.get(self.chat_guid).map_or(0, Vec::len);
            let before = rows(state);
            let reach = settle(state);
            if state.reach.insert(self.chat_guid.to_owned(), reach) != Some(reach) || rows(state) != before {
                push_event(events, StoreEvent::Thread(self.chat_guid.to_owned()));
            }
            let held = inner
                .private
                .lock()
                .paging
                .get_mut(self.chat_guid)
                .map(|paging| std::mem::take(&mut paging.held))
                .unwrap_or_default();
            followups.extend(inner.apply_swept(state, events, held, Arrival::History));
            Some(followups)
        });
        let committed = followups.is_some();
        self.store.follow_up(followups.into_iter().flatten());
        committed
    }
}

impl Drop for PageRequest<'_> {
    fn drop(&mut self) {
        let mut private = self.store.inner.private.lock();
        if let Some(paging) = private.paging.get_mut(self.chat_guid) {
            paging.pages -= 1;
            // What a page that never came was to bring, the next one brings.
            if paging.pages == 0 {
                private.paging.remove(self.chat_guid);
            }
        }
    }
}

/// The pages of one chat that are on their way.
#[derive(Default)]
struct Paging {
    pages: usize,
    /// What the sweep or the stream found meanwhile that only has a place once they are here.
    held: Vec<Message>,
    /// The messages the stream told about meanwhile, each with the number of its last tell. It knows
    /// more than the pages asked for before that.
    told: HashMap<String, usize>,
    tells: usize,
}

impl Paging {
    fn tell(&mut self, guid: &str) {
        self.tells += 1;
        self.told.insert(guid.to_owned(), self.tells);
    }
}

/// How a message got here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arrival {
    /// Written here.
    Local,
    /// The server announced it just now.
    Socket,
    /// The server announced a change to it just now.
    Changed,
    /// A pass found it: stored or changed since the last one.
    CatchUp,
    /// It reached the Mac just now, whatever its date, on a stream that leaves none out.
    Stored,
    /// The same, for one that reached the Mac while this was not connected.
    Replayed { stored_at: Millis },
    /// Paged in with the thread it belongs to.
    History,
}

impl Arrival {
    /// The server announces it once, when it is new.
    fn told(self) -> bool {
        self == Arrival::Socket || self.streamed()
    }

    fn streamed(self) -> bool {
        matches!(self, Arrival::Stored | Arrival::Replayed { .. })
    }
}

/// News from a chat that is not here yet, or that is held until the rest was told.
struct Unplaced {
    message: Arc<Message>,
    target: Option<Arc<Message>>,
    arrival: Arrival,
}

/// The messages last announced, by this run or one before it. A thread can let go of a
/// row and read it again, and the server sends some twice, so the rows cannot say what
/// was news before.
#[derive(Default)]
struct Announced {
    order: VecDeque<String>,
    guids: HashSet<String>,
    /// The rows the run before left on disk: it announced what there was to announce.
    before: HashSet<String>,
}

impl Announced {
    /// False when it already was.
    fn insert(&mut self, guid: &str) -> bool {
        if !self.guids.insert(guid.to_owned()) {
            return false;
        }
        self.order.push_back(guid.to_owned());
        if self.order.len() > ANNOUNCED {
            self.order.pop_front().map(|oldest| self.guids.remove(&oldest));
        }
        // Noted all the same: what comes twice can come again when its row is no longer kept.
        !self.before.contains(guid)
    }
}

/// What `apply_message` leaves to do once the write lock is released.
#[derive(Default)]
struct Followup {
    read_receipt: Option<String>,
    fetch_chat: Option<String>,
}

#[derive(Default)]
struct Private {
    prefs: HashMap<String, ChatPrefs>,
    pending_reactions: HashMap<String, Vec<PendingReaction>>,
    typing_timers: HashMap<String, AbortHandle>,
    typing_sent: HashSet<String>,
    /// Chats marked unread here: the Mac's mark-unread leaves `dateRead` alone, so a re-read of the list would clear the dot.
    forced_unread: HashSet<String>,
    /// Chats read here, with the date of the newest message that read
    /// covered. chat.db only records a read when the Mac sends the receipt, so
    /// without this the next pass over the list would put the dot back.
    read_locally: HashMap<String, Millis>,
    /// The conversation last clicked, scrolled or typed in, and when. Only it
    /// reads incoming messages, and only for `ENGAGED_FOR` after that, so a
    /// thread left open on an idle screen leaves the phone and watch to ring.
    engaged: Option<(String, tokio::time::Instant)>,
    typing_shown: HashMap<String, AbortHandle>,
    draft_sync_timers: HashMap<String, AbortHandle>,
    /// When the composer for a chat was last typed into, so a stale remote draft never overwrites newer local text.
    draft_edited_at: HashMap<String, Millis>,
    reconcile_timer: Option<AbortHandle>,
    reconciling: bool,
    /// Passes claimed so far, so `start` can tell the reconnect already began one.
    reconcile_passes: u64,
    /// Passes in a row that ended in an error; reset by the first that completes.
    reconcile_failures: u32,
    warming: bool,
    /// Attachments the background pass could not download this connection. The server answers the same way every 30 s, so they wait for a reconnect or a click.
    warm_failed: HashSet<String>,
    warming_focus: bool,
    details_open: bool,
    locations_timer: Option<AbortHandle>,
    locations_stream: Option<AbortHandle>,
    last_locations_fetch_at: Millis,
    /// When a read (a poll answer or a push) last landed, so a slow poll cannot overwrite a newer push.
    last_locations_at: Millis,
    focus_timer: Option<AbortHandle>,
    /// Focus key to when it was last asked about, so a poll and the background pass do not ask twice.
    focus_checked_at: HashMap<String, Millis>,
    announced: Announced,
    /// News from chats that are not here yet.
    unplaced: VecDeque<Unplaced>,
    /// Every change up to here, by the Mac's clock, was left to paging the threads
    /// again, and so was every change dated later than that moment. From then on a date
    /// that is still to come is not asked for until it has: what a clock that runs ahead
    /// wrote would come back with every pass.
    changes_repaged: Option<Millis>,
    /// How often each message without its attachment was asked for again, and when last.
    pending_asked: HashMap<String, (u32, tokio::time::Instant)>,
    outbox: VecDeque<OutboxItem>,
    /// The one file that is in memory, or on its way there. The next one waits until it is sent.
    preparation: Option<Preparation>,
    /// Chats the server is being asked to delete. A second click asks nothing, and what is
    /// written in one of them waits for the answer.
    deleting: HashSet<String>,
    flushing: bool,
    /// `watch_deadlines` runs.
    watching: bool,
    /// The send whose request is under way. The request has a time limit of its own.
    in_flight: Option<String>,
    /// The one the server last named.
    account: Option<String>,
    /// Whether a pass has completed since the connection last came up.
    caught_up: bool,
    /// The stream still tells what happened while this was not connected. News waits: what
    /// comes next can say that it was read.
    replaying: bool,
    /// Whether a chat is pinned and muted on the Mac, from a server that says so.
    on_mac: HashMap<String, (bool, bool)>,
    /// The Mac is not connected to Apple.
    apple_offline: bool,
    /// Per chat with pages on their way.
    paging: HashMap<String, Paging>,
    /// Moves on when every thread is to be paged again, which makes the pages asked for before it useless.
    paging_epoch: u64,
    event_loop: Option<AbortHandle>,
    /// Asks the event loop to apply everything the transport has already queued.
    barrier: Option<mpsc::UnboundedSender<oneshot::Sender<()>>>,
    batch_depth: usize,
    batched: Vec<StoreEvent>,
}

impl MessagesStore {
    /// Builds the store; nothing runs until `start`. `runtime` is where every task the store spawns goes.
    pub fn new(transport: Arc<dyn Transport>, mut options: StoreOptions, runtime: tokio::runtime::Handle) -> Self {
        let agent = options.agent.take().map(|config| MacAgentClient::new(config, reqwest::Client::new()));
        let after = options.after.take();
        let state = AppState {
            reaction_counts: std::mem::take(&mut options.reaction_counts),
            ..AppState::new(options.gif_favorites.clone())
        };
        let private = Private { prefs: options.prefs.clone(), ..Private::default() };
        let (events, _) = broadcast::channel(1024);
        let new_message = options.cache.as_ref().and_then(|cache| cache.file().parent()).map(Keeper::new);
        let inner = Arc::new_cyclic(|me| Inner {
            transport,
            runtime,
            state: Outer::new(state),
            events,
            options,
            agent: RwLock::new(agent),
            after: Mutex::new(after),
            lifecycle: tokio::sync::Mutex::new(()),
            restored: AtomicBool::new(false),
            private: InnerMutex::new(private),
            directory: InnerRwLock::new(Arc::new(ContactIndex::default())),
            stopped: AtomicBool::new(false),
            wake: Notify::new(),
            outbox_changed: Notify::new(),
            outbox_rests: Notify::new(),
            new_message,
            starting: watch::Sender::new(0),
            me: me.clone(),
        });
        Self { inner }
    }

    /// Port of `subscribe`. Capacity is large enough that only a stalled UI lags.
    pub fn events(&self) -> broadcast::Receiver<StoreEvent> {
        self.inner.events.subscribe()
    }

    /// Port of `getSnapshot`. Hold the guard for a render at most, never across an await.
    pub fn state(&self) -> RwLockReadGuard<'_, AppState> {
        self.inner.state.read()
    }

    /// The Mac agent, when one is configured. Map snapshots go through it without touching the store.
    pub fn agent(&self) -> Option<MacAgentClient> {
        self.inner.agent.read().clone()
    }

    /// Whether `agent` is still the one configured, asked of an answer it gave.
    fn is_agent(&self, agent: &MacAgentClient) -> bool {
        self.inner.agent.read().as_ref().is_some_and(|now| now.config() == agent.config())
    }

    /// Talks to another Mac agent, or to the same one with another token, from here
    /// on. The conversations, the outbox and the server connection stay as they are.
    pub fn set_agent(&self, config: Option<AgentConfig>) {
        {
            let mut agent = self.inner.agent.write();
            if agent.as_ref().map(MacAgentClient::config) == config.as_ref() {
                return;
            }
            *agent = config.map(|config| MacAgentClient::new(config, reqwest::Client::new()));
        }
        let details_open = {
            let mut private = self.inner.private.lock();
            private.last_locations_fetch_at = 0;
            private.last_locations_at = 0;
            private.details_open
        };
        self.inner.update(|state, events| {
            state.locations = HashMap::new();
            state.find_my = FindMyState::Off;
            push_event(events, StoreEvent::Locations);
        });
        self.set_details_open(false);
        self.set_details_open(details_open);
        let store = self.clone();
        self.spawn(async move {
            tokio::join!(store.sync_prefs(), store.refresh_locations());
        });
    }

    pub fn transport(&self) -> &Arc<dyn Transport> {
        &self.inner.transport
    }

    /// Selects `chat_guid` and reads it: what a click in the sidebar, the
    /// switcher or a next/previous shortcut means. `select_chat` alone, which
    /// startup uses, opens without reading.
    pub async fn open_chat(&self, chat_guid: &str) {
        self.select_chat(Some(chat_guid)).await;
        self.engage(chat_guid);
    }

    /// The runtime every async method runs on, for work that must be aborted
    /// as a unit rather than fired and forgotten (video playback).
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.inner.runtime
    }

    /// Runs `future` on the store's runtime. The UI uses this for every async method.
    pub fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.inner.runtime.spawn(future);
    }

    fn spawn_task<F>(&self, future: F) -> AbortHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.inner.runtime.spawn(future).abort_handle()
    }

    fn stopped(&self) -> bool {
        self.inner.stopped.load(Ordering::SeqCst)
    }

    fn online(&self) -> bool {
        self.inner.state.read().status == ConnectionStatus::Online
    }

    fn page_size(&self) -> u32 {
        self.inner.options.page_size.unwrap_or(PAGE)
    }

    /// A sleep that `stop()` and a reconnect can cut short.
    async fn pause(&self, ms: u64) {
        let woken = self.inner.wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        if self.stopped() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
            _ = woken => {}
        }
    }

    async fn until_stopped(&self) {
        loop {
            let woken = self.inner.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            if self.stopped() {
                return;
            }
            woken.await;
        }
    }

    /// Port of `start`: paints from the cache, connects with backoff, then reconciles or loads chats and starts the timers.
    pub async fn start(&self) {
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.stop_the_one_before().await;
        tokio::select! {
            biased;
            () = self.until_stopped() => {}
            () = self.run() => {}
        }
    }

    async fn stop_the_one_before(&self) {
        let before = self.inner.after.lock().take();
        if let Some(before) = before {
            Box::pin(before.stop()).await;
        }
    }

    /// Paints what the run before left on disk, and says whether there was a chat list in it.
    async fn restore(&self) -> bool {
        let loaded = match &self.inner.options.cache {
            Some(cache) => cache.load().await,
            None => Ok(None),
        };
        let readable = loaded.is_ok();
        let mut cached = loaded.unwrap_or_else(|error| {
            tracing::warn!("cache: {}", scrub(error));
            self.inner.set_error(CACHE_UNREADABLE.to_owned());
            None
        });
        if let Some(keeper) = self.inner.new_message.as_ref().filter(|_| readable) {
            let (sent, queued) = cached.as_mut().map(|cached| copies_in(cached, keeper)).unwrap_or_default();
            keeper.take_up(sent.union(&queued).cloned().collect(), queued).await;
        }
        let listed = cached.as_ref().is_some_and(|cached| !cached.chats.is_empty());
        if let Some(cached) = cached {
            self.paint_cached(cached);
        }
        self.inner.restored.store(true, Ordering::SeqCst);
        if !self.inner.private.lock().outbox.is_empty() {
            self.inner.save_or_retry().await;
        }
        let store = self.clone();
        self.spawn(async move { store.watch_deadlines().await });
        listed
    }

    async fn run(&self) {
        let from_cache = self.restore().await;
        self.spawn_event_loop();
        let passes = self.inner.private.lock().reconcile_passes;
        if self.connect_until_up().await.is_some() {
            self.catch_up(from_cache, passes).await;
        }
    }

    /// The rest of the launch, once there is a server: `passes` had begun before.
    async fn catch_up(&self, from_cache: bool, passes: u64) {
        let table = self.inner.transport.table();
        if (from_cache || table.is_none()) && !self.inner.state.read().chats.is_empty() {
            // Painted from disk already; bring the list and the open thread up to date.
            // The transition to online usually started a pass already; a second would re-read the open thread for nothing.
            if self.inner.private.lock().reconcile_passes == passes {
                self.reconcile().await;
            }
            let unpaged = {
                let state = self.inner.state.read();
                state.selected_chat.clone().filter(|selected| !state.reach.contains_key(selected))
            };
            if let Some(selected) = unpaged {
                self.load_older(&selected, false).await;
            }
        } else {
            // Taken before anything is paged: a row stored in between is then read twice, not missed.
            if let Some(table) = table {
                match table.latest_row().await {
                    Ok(latest) => self.follow_from(latest),
                    Err(error) => tracing::warn!("cursor: {}", scrub(error)),
                }
            }
            if let Err(error) = self.refresh_chats().await {
                tracing::warn!("chats: {}", scrub(error));
            }
            self.inner.private.lock().caught_up = true;
        }
        let first = {
            let state = self.inner.state.read();
            if state.selected_chat.is_none() { state.chats.first().map(|chat| chat.guid.clone()) } else { None }
        };
        if let Some(first) = first {
            self.select_chat(Some(&first)).await;
        }
        if self.inner.state.read().capabilities.scheduled_messages {
            self.refresh_scheduled().await;
        }
        self.start_timers();
        let store = self.clone();
        self.spawn(async move { store.sync_prefs().await });
        let store = self.clone();
        self.spawn(async move { store.refresh_locations().await });
        let store = self.clone();
        self.spawn(async move { store.warm_threads().await });
        let store = self.clone();
        self.spawn(async move {
            let selected = store.inner.state.read().selected_chat.clone();
            store.refresh_focus(selected.as_deref(), None).await;
        });
    }

    fn paint_cached(&self, mut cached: CachedState) {
        let contacts = cached.contacts.clone();
        let outbox = std::mem::take(&mut cached.outbox);
        // Only the mark of the kind of server that is there now says how far these rows reach.
        if self.inner.transport.table().is_some() {
            cached.stream = None;
        } else {
            cached.cursor = None;
            cached.stream = cached.stream.filter(|_| !cached.chats.is_empty());
            self.inner.note_on_mac(cached.chats.iter().map(|chat| &**chat));
        }
        if let Some(point) = &cached.stream {
            self.inner.transport.resume_from(point.clone());
        }
        {
            let last = cached.chats.iter().filter_map(|chat| chat.last_message.as_ref());
            let rows = cached.messages.values().flatten().map(|row| &**row).chain(last);
            let guids =
                rows.flat_map(|row| std::iter::once(&row.guid).chain(row.tapbacks.iter().map(|tapback| &tapback.guid)));
            let before = guids.cloned().collect();
            let mut private = self.inner.private.lock();
            private.announced.before = before;
            for guid in std::mem::take(&mut cached.announced) {
                private.announced.insert(&guid);
            }
            private.read_locally = std::mem::take(&mut cached.read_at);
            private.account = cached.server_account.take();
        }
        *self.inner.directory.write() = Arc::new(ContactIndex::new(&contacts));
        self.inner.update(|state, events| {
            let chats: Vec<Arc<Chat>> = cached.chats.iter().map(|chat| self.inner.with_prefs_arc(chat)).collect();
            let selected = cached
                .selected_chat
                .filter(|selected| cached.chats.iter().any(|chat| &chat.guid == selected))
                .or_else(|| cached.chats.first().map(|chat| chat.guid.clone()));
            if cached.cursor.is_some() || cached.stream.is_some() {
                let oldest = cached
                    .messages
                    .iter()
                    .filter_map(|(guid, list)| Some((guid.clone(), Reach::From(list.first()?.date))));
                state.reach = oldest.collect();
            }
            state.cursor = cached.cursor;
            state.stream = cached.stream;
            for guid in cached.messages.keys() {
                push_event(events, StoreEvent::Thread(guid.clone()));
            }
            state.messages = cached.messages;
            state.contacts = cached.contacts;
            state.last_sync_at = cached.synced_at;
            state.selected_chat = selected;
            push_event(events, StoreEvent::Contacts);
            push_event(events, StoreEvent::Selection);
            self.inner.set_chats(state, events, chats);
            self.inner.restore_outbox(state, events, outbox);
        });
        self.inner.transport.seed_contacts(&contacts);
    }

    fn spawn_event_loop(&self) {
        let mut rx = self.inner.transport.subscribe();
        let (barrier_tx, mut barrier_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        let store = self.clone();
        let task = self.spawn_task(async move {
            loop {
                tokio::select! {
                    biased;
                    event = rx.recv() => match event {
                        Some(event) => store.handle(event),
                        None => {
                            while let Some(ack) = barrier_rx.recv().await {
                                let _ = ack.send(());
                            }
                            return;
                        }
                    },
                    ack = barrier_rx.recv() => {
                        let Some(ack) = ack else { return };
                        while let Ok(event) = rx.try_recv() {
                            store.handle(event);
                        }
                        let _ = ack.send(());
                    }
                }
            }
        });
        let mut private = self.inner.private.lock();
        if let Some(previous) = private.event_loop.replace(task) {
            previous.abort();
        }
        private.barrier = Some(barrier_tx);
    }

    /// Applies every transport event queued so far. A socket event the transport
    /// sent before `connect` returned has landed once this resolves.
    async fn sync_events(&self) {
        let barrier = self.inner.private.lock().barrier.clone();
        let Some(barrier) = barrier else { return };
        let (tx, rx) = oneshot::channel();
        if barrier.send(tx).is_ok() {
            let _ = rx.await;
        }
    }

    /// Port of `stop`: cancels every timer and stream, sends owed typing stops, waits
    /// for the send under way, disconnects and writes the cache for the last time.
    /// Whoever calls it while it runs waits for the same end.
    pub async fn stop(&self) {
        self.inner.stopped.store(true, Ordering::SeqCst);
        self.inner.wake.notify_waiters();
        self.inner.outbox_changed.notify_one();
        self.inner.save_or_retry().await;
        let _lifecycle = self.inner.lifecycle.lock().await;
        self.stop_the_one_before().await;
        // Written here before what was on disk was read: the two go back together.
        if !self.inner.restored.load(Ordering::SeqCst) && self.pending_sends() > 0 {
            self.restore().await;
        }
        let owed: Vec<String> = {
            let mut guard = self.inner.private.lock();
            let private = &mut *guard;
            let handles = [
                private.event_loop.take(),
                private.reconcile_timer.take(),
                private.locations_timer.take(),
                private.locations_stream.take(),
                private.focus_timer.take(),
            ];
            for handle in handles.into_iter().flatten() {
                handle.abort();
            }
            private.barrier = None;
            private.preparation = None;
            for (_, handle) in private
                .typing_timers
                .drain()
                .chain(private.typing_shown.drain())
                .chain(private.draft_sync_timers.drain())
            {
                handle.abort();
            }
            private.typing_sent.drain().collect()
        };
        let transport = self.inner.transport.clone();
        let typing =
            futures_util::future::join_all(owed.iter().map(|chat_guid| transport.set_typing(chat_guid, false)));
        let mut starting = self.inner.starting.subscribe();
        let (_, rested, _) = tokio::join!(
            tokio::time::timeout(STOP_GRACE, typing),
            tokio::time::timeout(STOP_GRACE, self.outbox_rested()),
            tokio::time::timeout(STOP_GRACE, async { starting.wait_for(|count| *count == 0).await.is_ok() })
        );
        if rested.is_err() {
            tracing::warn!("outbox: stopped with a send under way");
        }
        transport.disconnect().await;
        if let Some(cache) = &self.inner.options.cache {
            self.inner.save_or_retry().await;
            cache.close().await;
        }
        if let Some(keeper) = &self.inner.new_message {
            keeper.close().await;
        }
    }

    async fn outbox_rested(&self) {
        loop {
            let rests = self.inner.outbox_rests.notified();
            tokio::pin!(rests);
            rests.as_mut().enable();
            if !self.inner.private.lock().flushing {
                return;
            }
            rests.await;
        }
    }

    /// Keeps trying with backoff until the server answers. Only `stop()` gives up.
    async fn connect_until_up(&self) -> Option<ServerInfo> {
        let mut delay = CONNECT_RETRY_MS;
        while !self.stopped() {
            match self.inner.transport.connect().await {
                Ok(info) => {
                    self.sync_events().await;
                    self.read_server(info.clone());
                    return Some(info);
                }
                Err(error) => {
                    self.sync_events().await;
                    self.inner.update(|state, events| {
                        state.status = ConnectionStatus::Offline;
                        state.connection_error = Some(error.to_string());
                        push_event(events, StoreEvent::Connection);
                    });
                    self.pause(delay).await;
                    delay = (delay * 2).min(CONNECT_RETRY_MAX_MS);
                }
            }
        }
        None
    }

    /// An answer that was asked for. A stream has told of the features by itself, maybe after this was read.
    fn read_server(&self, info: ServerInfo) {
        let streams = self.inner.transport.table().is_none();
        self.learn_server(|known| {
            let told = known.and_then(|known| known.features.clone()).filter(|_| streams);
            Some(ServerInfo { features: told.or(info.features), ..info })
        });
    }

    /// `merge` gets what is known by now and says what is known from here on, under one lock: an answer
    /// and an event that come at once both count.
    fn learn_server(&self, merge: impl FnOnce(Option<&ServerInfo>) -> Option<ServerInfo>) {
        self.inner.update(|state, events| {
            let Some(info) = merge(state.server.as_ref()) else { return };
            // What is written while the server names none was written for the last one it named.
            if let Some(account) = info.account() {
                self.inner.private.lock().account = Some(account.clone());
            }
            if state.server.as_ref() == Some(&info) {
                return;
            }
            state.capabilities = capabilities_for(Some(&info));
            state.server = Some(info);
            push_event(events, StoreEvent::Connection);
        });
    }

    /// Port of `setDetailsOpen`: the details panel drives the Find My stream and poll.
    pub fn set_details_open(&self, open: bool) {
        self.inner.private.lock().details_open = open;
        if !open {
            let mut private = self.inner.private.lock();
            for handle in [private.locations_timer.take(), private.locations_stream.take()].into_iter().flatten() {
                handle.abort();
            }
            return;
        }
        if self.inner.transport.kind() == TransportKind::Demo {
            self.apply_friends(&crate::demo::friends());
            return;
        }
        if self.agent().is_none() || self.inner.private.lock().locations_timer.is_some() {
            return;
        }
        let store = self.clone();
        let timer = self.spawn_task(async move {
            store.refresh_locations().await;
            loop {
                tokio::time::sleep(Duration::from_millis(LOCATIONS_POLL_MS)).await;
                store.refresh_locations().await;
            }
        });
        let store = self.clone();
        let stream = self.spawn_task(async move { store.stream_locations().await });
        let mut private = self.inner.private.lock();
        private.locations_timer = Some(timer);
        if let Some(previous) = private.locations_stream.replace(stream) {
            previous.abort();
        }
    }

    fn apply_friends(&self, friends: &[FriendLocation]) {
        let mut locations = HashMap::new();
        for friend in friends {
            for address in &friend.addresses {
                locations.insert(normalize_address(address), friend.clone());
            }
        }
        let now = now_ms();
        self.inner.private.lock().last_locations_at = now;
        self.inner.update(|state, events| {
            // A push arrives whenever any Find My cache changes, which is usually no news about anyone in a chat.
            if state.find_my == FindMyState::Ok && state.locations == locations {
                return;
            }
            state.locations = locations;
            state.locations_updated_at = now;
            state.find_my = FindMyState::Ok;
            push_event(events, StoreEvent::Locations);
        });
    }

    /// The agent pushes a snapshot as Find My writes one, so an open panel shows
    /// a move within a second or so instead of at the next poll. Reconnects with
    /// backoff for as long as the panel is open; an agent too old to serve the
    /// stream is left to the poll.
    async fn stream_locations(&self) {
        let Some(agent) = self.agent() else { return };
        let mut delay = 1000;
        while !self.stopped() {
            let (tx, mut rx) = mpsc::channel(8);
            let stream = agent.stream_findmy(tx);
            tokio::pin!(stream);
            let result = loop {
                tokio::select! {
                    result = &mut stream => break result,
                    Some(snapshot) = rx.recv() => {
                        if let Some(friends) = &snapshot.friends {
                            self.apply_friends(friends);
                        }
                    }
                }
            };
            while let Ok(snapshot) = rx.try_recv() {
                if let Some(friends) = &snapshot.friends {
                    self.apply_friends(friends);
                }
            }
            match result {
                Ok(()) => delay = 1000,
                Err(AgentError::StreamUnsupported) => return,
                Err(error) => tracing::warn!("findmy: {}", scrub(error)),
            }
            self.pause(delay).await;
            delay = (delay * 2).min(LOCATIONS_STREAM_RETRY_MAX_MS);
        }
    }

    /// Port of `refreshLocations`. At most once per 20 s; a push that landed meanwhile wins.
    pub async fn refresh_locations(&self) {
        let Some(agent) = self.agent() else { return };
        let now = now_ms();
        {
            let mut private = self.inner.private.lock();
            if now - private.last_locations_fetch_at < LOCATIONS_MIN_INTERVAL_MS {
                return;
            }
            private.last_locations_fetch_at = now;
        }
        let answer = agent.friends().await;
        if !self.is_agent(&agent) {
            return;
        }
        match answer {
            Ok(response) => {
                // A push that landed while this request was in flight is the newer answer of the two.
                if self.inner.private.lock().last_locations_at >= now {
                    return;
                }
                self.apply_friends(&response.friends);
            }
            Err(error) => {
                // Quiet: a Mac with no agent running, or one that's asleep, is a normal state.
                tracing::warn!("findmy: {}", scrub(error));
                self.inner.update(|state, events| {
                    if state.find_my != FindMyState::Unavailable {
                        state.find_my = FindMyState::Unavailable;
                        push_event(events, StoreEvent::Locations);
                    }
                });
            }
        }
    }

    /// Port of `refreshFocus`. Returns whether it asked the helper. `ttl_ms` defaults to 45 000.
    pub async fn refresh_focus(&self, guid: Option<&str>, ttl_ms: Option<u64>) -> bool {
        let Some(guid) = guid else { return false };
        let address = {
            let state = self.inner.state.read();
            if !state.capabilities.focus_status || state.status != ConnectionStatus::Online {
                return false;
            }
            match state.chat(conversation_guid(&state.grouping, guid)) {
                Some(chat) if !chat.is_group => {}
                _ => return false,
            }
            match conversation_handles(&state, guid).into_iter().next() {
                Some(handle) => handle.address,
                None => return false,
            }
        };
        let key = focus_key(&address);
        let now = now_ms();
        {
            let mut private = self.inner.private.lock();
            let checked = private.focus_checked_at.get(&key).copied().unwrap_or(0);
            if now - checked < ttl_ms.unwrap_or(FOCUS_TTL_MS) as Millis {
                return false;
            }
            private.focus_checked_at.insert(key.clone(), now);
        }
        match self.inner.transport.focus_status(&address).await {
            Ok(status) => self.inner.update(|state, events| {
                if state.focus.get(&key) != Some(&status) {
                    state.focus.insert(key, status);
                    push_event(events, StoreEvent::Focus);
                }
            }),
            // A failure waits out the TTL like an answer does: retrying every pass
            // floods a helper that is already failing, and every call queues behind it.
            Err(error) => tracing::debug!("focus: {}", scrub(error)),
        }
        true
    }

    /// Keeps an answer for the most recent one-to-one chats so the sidebar can
    /// show the moon without each thread being opened first.
    async fn warm_focus(&self) {
        let capable = self.inner.state.read().capabilities.focus_status;
        {
            let mut private = self.inner.private.lock();
            if private.warming_focus || !capable {
                return;
            }
            private.warming_focus = true;
        }
        let chats: Vec<String> = {
            let state = self.inner.state.read();
            conversation_chats(&state)
                .into_iter()
                .filter(|chat| !chat.is_group)
                .take(FOCUS_CHATS)
                .map(|chat| chat.guid.clone())
                .collect()
        };
        for guid in chats {
            if self.stopped() || !self.online() {
                break;
            }
            if self.refresh_focus(Some(&guid), Some(FOCUS_WARM_TTL_MS)).await {
                self.pause(FOCUS_GAP_MS).await;
            }
        }
        self.inner.private.lock().warming_focus = false;
    }

    fn handle(&self, event: TransportEvent) {
        match event {
            TransportEvent::Connection { status, error } => {
                let was_offline = self.inner.update(|state, events| {
                    let was_offline = state.status != ConnectionStatus::Online;
                    let connection_error = if status == ConnectionStatus::Online { None } else { error };
                    if state.status != status || state.connection_error != connection_error {
                        state.status = status;
                        state.connection_error = connection_error;
                        push_event(events, StoreEvent::Connection);
                    }
                    if status != ConnectionStatus::Online {
                        self.inner.private.lock().caught_up = false;
                    }
                    was_offline
                });
                if status == ConnectionStatus::Online {
                    self.inner.private.lock().replaying = self.inner.transport.table().is_none();
                    let store = self.clone();
                    self.spawn(async move { store.flush_outbox().await });
                    let store = self.clone();
                    self.spawn(async move { store.ask_outcomes(true).await });
                }
                if status == ConnectionStatus::Online && was_offline {
                    self.inner.wake.notify_waiters();
                    self.inner.private.lock().warm_failed.clear();
                    let has_chats = !self.inner.state.read().chats.is_empty();
                    // The slot is claimed here, before the task runs, so a `reconcile`
                    // that `start` calls next finds it taken rather than running a second pass.
                    if has_chats && self.claim_reconcile() {
                        let store = self.clone();
                        self.spawn(async move { store.reconcile_claimed().await });
                    }
                    let store = self.clone();
                    self.spawn(async move { store.sync_prefs().await });
                }
            }
            TransportEvent::Server(info) => self.learn_server(|_| Some(info)),
            TransportEvent::Features(features) => {
                self.learn_server(|known| known.map(|known| ServerInfo { features: Some(features), ..known.clone() }));
            }
            TransportEvent::Contacts(contacts) => self.set_contacts(contacts),
            // iCloud stores messages from years ago on a new Mac, and the server announces them like any other.
            TransportEvent::Message(message) => self.apply_event(message, Arrival::Socket),
            TransportEvent::MessageChanged(message) => self.apply_event(message, Arrival::Changed),
            TransportEvent::Stored { message, stored_at, replayed } => {
                self.apply_event(message, if replayed { Arrival::Replayed { stored_at } } else { Arrival::Stored })
            }
            TransportEvent::MessageRemoved { guid } => {
                self.inner.update(|state, events| self.inner.remove_message(state, events, &guid))
            }
            TransportEvent::Chat(chat) => self.upsert_chat(chat),
            TransportEvent::ChatIcon { chat_guid, icon } => {
                self.inner.update(|state, events| {
                    self.inner.patch_chat(state, events, &chat_guid, |chat| chat.icon = Some(icon))
                });
            }
            TransportEvent::Synced { chats } => self.replace_all(chats),
            TransportEvent::Reached(point) => {
                self.inner.state.write().stream = Some(point);
                self.inner.schedule_cache();
            }
            TransportEvent::CaughtUp => self.inner.update(|state, events| {
                self.inner.private.lock().replaying = false;
                self.inner.announce_placed(state, events);
            }),
            TransportEvent::Sent { temp_guid, outcome } => {
                let item = self
                    .inner
                    .private
                    .lock()
                    .outbox
                    .iter()
                    .find(|item| item.temp_guid == temp_guid && item.confirmable())
                    .cloned();
                if let Some(item) = item {
                    self.take_answer(&item, outcome);
                    self.inner.save_soon();
                }
            }
            TransportEvent::ScheduledChanged => {
                let store = self.clone();
                self.spawn(async move { store.refresh_scheduled().await });
            }
            TransportEvent::AppleLink { up } => {
                self.inner.private.lock().apple_offline = !up;
                self.show_trouble();
            }
            TransportEvent::ChatRemoved { chat_guid } => self.inner.update(|state, events| {
                let next: Vec<Arc<Chat>> = state.chats.iter().filter(|chat| chat.guid != chat_guid).cloned().collect();
                self.inner.replace_chats(state, events, next);
            }),
            TransportEvent::Typing { chat_guid, typing } => self.inner.update(|state, events| {
                let guid = resolve_chat_guid(state, &chat_guid);
                self.inner.show_typing(state, events, &guid, typing);
            }),
            TransportEvent::Read { chat_guid, read } => self.inner.update(|state, events| {
                let guid = resolve_chat_guid(state, &chat_guid);
                let mut private = self.inner.private.lock();
                if read {
                    private.forced_unread.remove(&guid);
                } else {
                    private.read_locally.remove(&guid);
                }
                drop(private);
                self.inner.patch_chat(state, events, &guid, |chat| chat.unread = !read);
            }),
            TransportEvent::FaceTime { call_uuid, status, from, can_answer } => self.inner.update(|state, events| {
                let from = from.map(|handle| handle_name(&self.inner.directory.read().named(handle)).to_owned());
                if status == FaceTimeStatus::Ended {
                    if let Some(current) = &mut state.facetime
                        && current.call_uuid == call_uuid
                        && current.status != FaceTimeCallStatus::Ready
                    {
                        current.status = FaceTimeCallStatus::Ended;
                        push_event(events, StoreEvent::FaceTime);
                    }
                    return;
                }
                state.facetime = Some(FaceTimeCall {
                    call_uuid,
                    from,
                    status: FaceTimeCallStatus::Incoming,
                    can_answer,
                    link: None,
                    error: None,
                });
                push_event(events, StoreEvent::FaceTime);
            }),
        }
    }

    fn apply_event(&self, message: Message, arrival: Arrival) {
        let followup = self.inner.update(|state, events| {
            let streams = self.inner.transport.table().is_none();
            if streams && let Some(paging) = self.inner.private.lock().paging.get_mut(&message.chat_guid) {
                paging.tell(&message.guid);
            }
            if !state.before_window(&message) || self.inner.awaits(&message) {
                return Some(self.inner.apply_message(state, events, message, arrival));
            }
            if !streams {
                return None;
            }
            let message = self.inner.named_message(message);
            if is_news(&self.inner.private.lock(), &message, arrival, true, false) {
                self.inner.announce(state, events, Arc::new(message.clone()), None, arrival);
            }
            let read_receipt = arrival.streamed().then(|| self.inner.show_late(state, events, &message)).flatten();
            if let Some(paging) = self.inner.private.lock().paging.get_mut(&message.chat_guid) {
                paging.held.push(message);
            }
            Some(Followup { read_receipt, ..Followup::default() })
        });
        self.follow_up(followup);
    }

    fn set_contacts(&self, contacts: Vec<Contact>) {
        let directory = ContactIndex::new(&contacts);
        self.inner.update(|state, events| {
            if *state.contacts != contacts {
                state.contacts = Arc::new(contacts);
                push_event(events, StoreEvent::Contacts);
            }
            let contested = directory.contest(state.chats.iter().map(|chat| &**chat));
            self.inner.name_from(state, events, directory.with_contested(contested));
            self.inner.regroup(state, events);
        });
    }

    fn start_timers(&self) {
        let every = self.inner.options.reconcile_every_ms.unwrap_or(30_000);
        if every > 0 {
            let store = self.clone();
            let reconcile = self.spawn_task(async move {
                let timer = |every| {
                    let every = Duration::from_millis(every);
                    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
                    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
                    timer
                };
                let (mut pass, mut look) = (timer(every), timer(CATCH_UP_EVERY_MS));
                loop {
                    tokio::select! {
                        biased;
                        _ = pass.tick() => {
                            // A stream brings everything by itself, once a first pass got through.
                            if store.inner.transport.table().is_some() || !store.inner.private.lock().caught_up {
                                store.reconcile().await;
                            }
                            look.reset();
                        }
                        _ = look.tick() => store.look_for_rows().await,
                    }
                }
            });
            let store = self.clone();
            let focus = self.spawn_task(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(FOCUS_POLL_MS)).await;
                    let selected = store.inner.state.read().selected_chat.clone();
                    store.refresh_focus(selected.as_deref(), None).await;
                }
            });
            let mut private = self.inner.private.lock();
            private.reconcile_timer = Some(reconcile);
            private.focus_timer = Some(focus);
        }
    }

    /// Port of `reconcile`: chat list, open thread, then the rows stored since `cursor` in pages of ten.
    pub async fn reconcile(&self) {
        if self.claim_reconcile() {
            self.reconcile_claimed().await;
        }
    }

    /// One pass at a time, and only while online.
    fn claim_reconcile(&self) -> bool {
        let state = self.inner.state.read();
        if state.status != ConnectionStatus::Online {
            return false;
        }
        let mut private = self.inner.private.lock();
        if private.reconciling {
            return false;
        }
        private.reconciling = true;
        private.reconcile_passes += 1;
        true
    }

    /// The rows the socket said nothing about, without the rest of a pass.
    async fn look_for_rows(&self) {
        if self.inner.transport.table().is_none() {
            return;
        }
        {
            let state = self.inner.state.read();
            let mut private = self.inner.private.lock();
            if state.status != ConnectionStatus::Online || private.reconciling || !private.caught_up {
                return;
            }
            private.reconciling = true;
        }
        if let Err(error) = self.new_rows().await {
            tracing::debug!("catch up: {}", scrub(error));
        }
        let reconnected = {
            let mut private = self.inner.private.lock();
            private.reconciling = false;
            !private.caught_up
        };
        // The pass a reconnect asks for found the slot taken.
        if reconnected {
            self.reconcile().await;
        }
    }

    async fn new_rows(&self) -> Result<bool, TransportError> {
        let behind = self.rows_behind().await?;
        self.sweep_rows(behind).await
    }

    async fn reconcile_claimed(&self) {
        let started_at = now_ms();
        let outcome = self.reconcile_pass(started_at).await;
        if let Err(error) = &outcome {
            tracing::warn!("reconcile: {}", scrub(error));
        }
        self.note_reconcile(outcome.is_ok());
        self.inner.private.lock().reconciling = false;
        self.trim_messages();
        let store = self.clone();
        self.spawn(async move { store.warm_threads().await });
        let store = self.clone();
        self.spawn(async move { store.warm_focus().await });
    }

    /// Three failed passes in a row put a line in the footer without touching
    /// `status`: the socket is up, the REST side is not answering.
    fn note_reconcile(&self, completed: bool) {
        {
            let mut private = self.inner.private.lock();
            private.reconcile_failures = if completed { 0 } else { private.reconcile_failures + 1 };
        }
        self.show_trouble();
    }

    /// What is wrong while there is a connection.
    fn show_trouble(&self) {
        self.inner.update(|state, events| {
            if state.status != ConnectionStatus::Online {
                return;
            }
            let next = {
                let private = self.inner.private.lock();
                let refused = (private.reconcile_failures >= RECONCILE_FAILURES).then_some(RECONCILE_FAILED);
                refused.or(private.apple_offline.then_some(APPLE_OFFLINE)).map(str::to_owned)
            };
            if state.connection_error != next {
                state.connection_error = next;
                push_event(events, StoreEvent::Connection);
            }
        });
    }

    async fn reconcile_pass(&self, started_at: Millis) -> Result<(), TransportError> {
        // Beside the pass: the list with its photos can take minutes, and the transport reads one at a time.
        let store = self.clone();
        self.spawn(async move {
            if let Err(error) = store.inner.transport.refresh_contacts().await {
                tracing::warn!("contacts: {}", scrub(error));
            }
        });
        // A stream brings the chats, and every row of a thread that was paged.
        let table = self.inner.transport.table();
        let mut behind = 0;
        if table.is_some() {
            behind = self.rows_behind().await?;
            self.refresh_chats().await?;
        }
        // The open thread comes before the sweep: after a long absence the sweep
        // has many pages to walk and what is on screen must not wait for them.
        let open: Vec<String> = {
            let state = self.inner.state.read();
            let selected = state.selected_chat.clone();
            let members =
                selected.as_deref().map(|selected| conversation_members(&state.grouping, selected)).unwrap_or_default();
            members
                .into_iter()
                .filter(|member| {
                    (table.is_some() && Some(member) == selected.as_ref()) || !state.reach.contains_key(member)
                })
                .collect()
        };
        for chat_guid in open {
            match self.load_newest(&chat_guid).await {
                // One thread the server refuses must not keep the rest from catching up.
                Err(error @ TransportError::Server { .. }) => tracing::warn!("{}: {}", tag(&chat_guid), scrub(error)),
                other => other?,
            }
        }
        if table.is_some() && !(self.sweep_rows(behind).await? && self.sweep_changes(started_at).await?) {
            return Ok(());
        }
        self.inner.state.write().last_sync_at = started_at;
        self.inner.private.lock().caught_up = true;
        if self.inner.state.read().capabilities.scheduled_messages {
            self.refresh_scheduled().await;
        }
        if table.is_some() {
            self.refresh_pending().await;
        }
        Ok(())
    }

    /// An attachment that arrives after its message moves none of the dates
    /// `sweep_changes` asks about, so the messages still without theirs are read
    /// again: a few per pass, each less often the longer it stays the way it is.
    async fn refresh_pending(&self) {
        for guids in self.pending_turn().chunks(PENDING_BATCH) {
            if self.stopped() || !self.online() {
                return;
            }
            self.charge_turn(guids);
            let found = match self.inner.transport.messages_by_guid(guids).await {
                Ok(found) => found,
                Err(error) => {
                    tracing::warn!("attachments: {}", scrub(&error));
                    // Refused for something in this batch, or no answer at all: that is for a later pass.
                    if matches!(error, TransportError::Server { .. }) {
                        continue;
                    }
                    return;
                }
            };
            let followups: Vec<Followup> = self.inner.update(|state, events| {
                // Trimmed or deleted meanwhile, it would come back with a gap behind it.
                let here = found
                    .into_iter()
                    .filter(|message| state.find_message(&message.chat_guid, &message.guid).is_some())
                    .collect::<Vec<_>>();
                here.into_iter()
                    .map(|message| self.inner.apply_message(state, events, message, Arrival::History))
                    .collect()
            });
            self.follow_up(followups);
        }
    }

    /// The messages whose turn it is to be asked for again, up to `PENDING_BUDGET`.
    /// Half of that is for the open conversation, where someone is looking.
    fn pending_turn(&self) -> Vec<String> {
        let state = self.inner.state.read();
        let mut private = self.inner.private.lock();
        let now = tokio::time::Instant::now();
        let open: Vec<String> = state
            .selected_chat
            .as_deref()
            .map(|selected| conversation_members(&state.grouping, selected))
            .unwrap_or_default();
        let mut asked = std::mem::take(&mut private.pending_asked);
        let mut turn: Vec<(bool, u32, std::cmp::Reverse<Millis>, String)> = Vec::new();
        for message in state.messages.values().flatten().filter(|message| message.attachment_pending) {
            let here = open.contains(&message.chat_guid);
            let misses = match asked.remove(&message.guid) {
                Some((misses, last)) => {
                    private.pending_asked.insert(message.guid.clone(), (misses, last));
                    let wait = PENDING_WAIT.saturating_mul(1 << (misses - 1).min(16)).min(if here {
                        PENDING_WAIT
                    } else {
                        PENDING_WAIT_MAX
                    });
                    if now < last + wait {
                        continue;
                    }
                    misses
                }
                None => 0,
            };
            turn.push((!here, misses, std::cmp::Reverse(message.date), message.guid.clone()));
        }
        turn.sort();
        let elsewhere = turn.partition_point(|(elsewhere, ..)| !elsewhere);
        turn.drain(elsewhere.min(PENDING_BUDGET / 2)..elsewhere);
        turn.truncate(PENDING_BUDGET);
        turn.into_iter().map(|(.., guid)| guid).collect()
    }

    /// Asking counts as a miss until the attachment is there.
    fn charge_turn(&self, guids: &[String]) {
        let mut private = self.inner.private.lock();
        for guid in guids {
            let (misses, last) = private.pending_asked.entry(guid.clone()).or_insert((0, tokio::time::Instant::now()));
            *misses += 1;
            *last = tokio::time::Instant::now();
        }
    }

    /// How many messages the Mac stored since `cursor`. When the table is another
    /// one than before, or too many came in, every thread is paged again instead.
    async fn rows_behind(&self) -> Result<u64, TransportError> {
        let Some(table) = self.inner.transport.table() else { return Ok(0) };
        let cursor = self.inner.state.read().cursor.clone();
        if let Some(cursor) = cursor
            && let Some(behind) = table.rows_since(&cursor).await?.filter(|behind| *behind <= REPAGE_ROWS)
        {
            return Ok(behind);
        }
        let latest = table.latest_row().await?;
        self.follow_from(latest);
        Ok(0)
    }

    /// Moves the cursor past rows nobody walked.
    fn follow_from(&self, latest: RowCursor) {
        self.inner.state.write().cursor = Some(latest);
        self.repage_all();
    }

    /// The threads stay on screen and count as never paged.
    fn repage_all(&self) {
        self.inner.update(|state, events| {
            self.inner.private.lock().paging_epoch += 1;
            for (chat_guid, _) in state.reach.drain() {
                push_event(events, StoreEvent::Thread(chat_guid));
            }
        });
    }

    /// Walks the `left` messages stored after `cursor`. False when the pass was cut short.
    async fn sweep_rows(&self, mut left: u64) -> Result<bool, TransportError> {
        let Some(table) = self.inner.transport.table() else { return Ok(true) };
        let Some(start) = self.inner.state.read().cursor.as_ref().map(|cursor| cursor.row) else { return Ok(true) };
        let mut from = start;
        let mut asked = HashSet::new();
        while left > 0 {
            if self.stopped() || !self.online() {
                return Ok(false);
            }
            // Deleted messages leave holes; one this wide is not worth walking.
            if from - start > REPAGE_ROWS as i64 * 2 {
                let latest = table.latest_row().await?;
                self.follow_from(latest);
                break;
            }
            let through = from + i64::from(SWEEP_PAGE);
            let page = table.load_rows(from, through).await?;
            left = left.saturating_sub(page.len() as u64);
            from = through;
            let Some(last) = page.last().map(|last| RowCursor { row: last.row, guid: Some(last.message.guid.clone()) })
            else {
                continue;
            };
            self.fetch_unknown_chats(&page, &mut asked).await;
            self.apply_swept(page.into_iter().map(|stored| stored.message).collect(), Arrival::CatchUp);
            self.inner.state.write().cursor = Some(last);
            self.inner.schedule_cache();
        }
        Ok(true)
    }

    /// The chats of `page` that are not here yet, each asked for once per `asked`.
    async fn fetch_unknown_chats(&self, page: &[StoredMessage], asked: &mut HashSet<String>) {
        for StoredMessage { message, .. } in page {
            let unknown = |chat_guid: &str| self.inner.state.read().chat(chat_guid).is_none();
            if message.reaction.is_some() || !unknown(&message.chat_guid) || !asked.insert(message.chat_guid.clone()) {
                continue;
            }
            let chat = match self.inner.transport.get_chat(&message.chat_guid).await {
                Ok(chat) => chat,
                Err(error) => {
                    tracing::debug!("{}: {}", tag(&message.chat_guid), scrub(error));
                    continue;
                }
            };
            self.drop_read_while_waiting(&message.chat_guid).await;
            self.inner.drop_read(page.iter().map(|stored| &stored.message));
            // What the socket brought in the meantime knows more.
            if unknown(&message.chat_guid) {
                self.upsert_chat(chat);
            }
        }
    }

    /// Placing a chat announces what waited for it, and that can have been read since.
    async fn drop_read_while_waiting(&self, chat_guid: &str) {
        for guids in self.inner.waiting_for(chat_guid).chunks(PENDING_BATCH) {
            match self.inner.transport.messages_by_guid(guids).await {
                Ok(found) => self.inner.drop_read(found.iter()),
                Err(error) => tracing::debug!("{}: {}", tag(chat_guid), scrub(error)),
            }
        }
    }

    /// Receipts, edits and unsends the socket did not deliver. False when the pass was cut short.
    async fn sweep_changes(&self, started_at: Millis) -> Result<bool, TransportError> {
        let Some(table) = self.inner.transport.table() else { return Ok(true) };
        let last_sync = self.inner.state.read().last_sync_at;
        let (since, until) = {
            let repaged = self.inner.private.lock().changes_repaged;
            ((last_sync - CLOCK_SLACK_MS).max(repaged.unwrap_or(Millis::MIN)), repaged.map(|_| started_at))
        };
        let mut newest = since;
        let mut offset = 0;
        while u64::from(offset) < REPAGE_ROWS {
            if self.stopped() || !self.online() {
                return Ok(false);
            }
            let page = table.changed_messages(since, until, SWEEP_PAGE, offset).await?;
            offset += SWEEP_PAGE;
            // The other side's clock wrote some of these, and one that runs ahead must not hide what comes next.
            let dates = page
                .items
                .iter()
                .flat_map(|item| [item.date_read, item.date_delivered, item.date_edited, item.date_retracted])
                .flatten();
            let latest = dates.filter(|date| *date <= started_at).max().unwrap_or(since);
            newest = newest.max(latest);
            self.apply_swept(page.items, Arrival::History);
            if !page.has_more {
                return Ok(true);
            }
        }
        // More than is worth walking. The pages asked for from now on have all of
        // it, so no later pass goes over the same changes again.
        self.repage_all();
        self.inner.private.lock().changes_repaged = Some(newest);
        Ok(true)
    }

    fn apply_swept(&self, messages: Vec<Message>, arrival: Arrival) {
        let followups = self.inner.update(|state, events| self.inner.apply_swept(state, events, messages, arrival));
        self.follow_up(followups);
    }

    /// Reads the newest page of a thread and makes the rows here match it: what
    /// the Mac no longer has goes, and so does anything older when nothing says
    /// the two connect.
    async fn load_newest(&self, chat_guid: &str) -> Result<(), TransportError> {
        let known: HashSet<String> = {
            let state = self.inner.state.read();
            state.messages.get(chat_guid).into_iter().flatten().map(|row| row.guid.clone()).collect()
        };
        let mut request = PageRequest::new(self, chat_guid);
        loop {
            // First, so that a reset after it asks for the page again.
            let epoch = self.inner.private.lock().paging_epoch;
            request.renew();
            let page = self
                .inner
                .transport
                .load_messages(chat_guid, LoadMessagesOptions { limit: self.page_size(), before: None, offset: 0 })
                .await?;
            let floor = page.items.first().map(|message| message.date).filter(|_| page.has_more);
            let listed: HashSet<String> = page.items.iter().map(|message| message.guid.clone()).collect();
            let committed = request.commit(epoch, page.items, None, |state| {
                let before = state.reach.get(chat_guid).copied();
                let list = state.messages.entry(chat_guid.to_owned()).or_default();
                list.retain(|row| {
                    // One from before the page would stand in front of a gap.
                    let arrived_since =
                        !known.contains(&row.guid) && (before.is_some() || floor.is_none_or(|floor| row.date >= floor));
                    row.local()
                        || arrived_since
                        || listed.contains(&row.guid)
                        || (before.is_some() && floor.is_some_and(|floor| row.date <= floor))
                });
                match (before, floor) {
                    (_, None) => Reach::Whole,
                    (None, Some(floor)) => Reach::From(floor),
                    (Some(Reach::From(oldest)), Some(floor)) => Reach::From(oldest.min(floor)),
                    (Some(Reach::Whole), Some(_)) => Reach::Whole,
                }
            });
            if committed {
                return Ok(());
            }
        }
    }

    /// Pages the threads nobody has opened yet, most recent conversation first,
    /// one page at a time with a gap between them, so opening one paints from memory.
    async fn warm_threads(&self) {
        let budget = self.inner.options.warm_chats.unwrap_or(WARM_CHATS);
        if budget == 0 {
            return;
        }
        {
            let mut private = self.inner.private.lock();
            if private.warming {
                return;
            }
            private.warming = true;
        }
        let chats: Vec<String> =
            self.inner.state.read().chats.iter().take(budget).map(|chat| chat.guid.clone()).collect();
        for (index, guid) in chats.iter().enumerate() {
            if self.stopped() || !self.online() {
                break;
            }
            // Never paged, or paged so thin that opening it would page again: the
            // sweep leaves a chat holding the two rows it happened to touch.
            let (reach, loaded) = {
                let state = self.inner.state.read();
                (state.reach.get(guid).copied(), state.messages.get(guid).map_or(0, Vec::len))
            };
            if reach.is_none() || (matches!(reach, Some(Reach::From(_))) && loaded < WARM_MESSAGES) {
                self.load_older(guid, true).await;
                self.pause(WARM_GAP_MS).await;
            }
            if index < WARM_MEDIA_CHATS {
                self.warm_media(guid).await;
            }
        }
        self.inner.private.lock().warming = false;
    }

    /// Downloads the photos, videos and voice notes in a chat's most recent
    /// messages, so a thread opens with its media on disk.
    async fn warm_media(&self, chat_guid: &str) {
        let recent: Vec<Arc<Message>> = {
            let state = self.inner.state.read();
            let list = state.messages.get(chat_guid).map(Vec::as_slice).unwrap_or_default();
            list[list.len().saturating_sub(WARM_MEDIA_MESSAGES)..].to_vec()
        };
        for message in recent {
            for attachment in &message.attachments {
                if self.stopped() || !self.online() {
                    return;
                }
                if attachment.local_path.is_some() || attachment.hidden {
                    continue;
                }
                let budget = warm_budget(&attachment.mime);
                if budget == 0
                    || attachment.bytes > budget
                    || self.inner.private.lock().warm_failed.contains(&attachment.guid)
                {
                    continue;
                }
                // A file the server cannot produce is left to the click on the placeholder.
                if self
                    .attachment_src(
                        chat_guid,
                        &message.guid,
                        &attachment.guid,
                        &attachment.name,
                        Some(&attachment.mime),
                    )
                    .await
                    .is_err()
                {
                    self.inner.private.lock().warm_failed.insert(attachment.guid.clone());
                }
                self.pause(WARM_MEDIA_GAP_MS).await;
            }
        }
    }

    /// Drops the oldest rows of every conversation but the open one. A chat that
    /// loses rows reaches less far back, since paging into them again has to keep working.
    fn trim_messages(&self) {
        self.inner.update(|state, events| {
            let open: HashSet<String> = state
                .selected_chat
                .as_deref()
                .map(|selected| conversation_members(&state.grouping, selected).into_iter().collect())
                .unwrap_or_default();
            for (guid, list) in state.messages.iter_mut() {
                if open.contains(guid) || list.len() <= KEEP_MESSAGES {
                    continue;
                }
                let mut spare = list.len() - KEEP_MESSAGES;
                // A row the server does not have cannot be paged back in.
                list.retain(|row| {
                    let kept = spare == 0 || row.local();
                    spare = spare.saturating_sub(1);
                    kept
                });
                if let Some(reach) = state.reach.get(guid).copied() {
                    match list.iter().find(|row| !row.local() && reach.holds(row.date)) {
                        Some(oldest) => state.reach.insert(guid.clone(), Reach::From(oldest.date)),
                        None => state.reach.remove(guid),
                    };
                }
                push_event(events, StoreEvent::Thread(guid.clone()));
            }
        });
    }

    /// Port of `refreshScheduled`.
    pub async fn refresh_scheduled(&self) {
        match self.inner.transport.list_scheduled().await {
            Ok(scheduled) => self.inner.update(|state, events| {
                if state.scheduled != scheduled {
                    state.scheduled = scheduled;
                    push_event(events, StoreEvent::Scheduled);
                }
            }),
            Err(error) => tracing::warn!("scheduled: {}", scrub(error)),
        }
    }

    /// Port of `refreshChats`: pages of 200 up to 5000, keeps unchanged rows' Arcs.
    pub async fn refresh_chats(&self) -> Result<(), crate::transport::TransportError> {
        let started_at = now_ms();
        let newest_before: HashMap<String, Option<String>> = self
            .inner
            .state
            .read()
            .chats
            .iter()
            .map(|chat| (chat.guid.clone(), chat.last_message.as_ref().map(|message| message.guid.clone())))
            .collect();
        let mut chats: Vec<Chat> = Vec::new();
        let mut offset = 0;
        let mut complete = false;
        while offset < CHAT_LIMIT {
            let page = self
                .inner
                .transport
                .list_chats(ListChatsOptions { limit: Some(CHAT_PAGE), offset: Some(offset) })
                .await?;
            for chat in &page.items {
                self.drop_read_while_waiting(&chat.guid).await;
            }
            chats.extend(page.items);
            complete = !page.has_more;
            // On first load the first page is enough to paint. A refresh keeps the
            // full list on screen until the new one is complete.
            if offset == 0 {
                self.inner.update(|state, events| {
                    if state.chats.is_empty() && !chats.is_empty() {
                        let first: Vec<Arc<Chat>> = chats
                            .iter()
                            .map(|chat| Arc::new(self.inner.with_prefs(&self.inner.named_chat(chat.clone()))))
                            .collect();
                        self.inner.set_chats(state, events, first);
                    }
                });
            }
            if !page.has_more {
                break;
            }
            offset += CHAT_PAGE;
        }
        self.inner.batch(|| {
            for chat in &chats {
                if let Some(last) = &chat.last_message
                    && last.reaction.is_some()
                {
                    self.inner.update(|state, events| self.inner.stash_reaction(state, events, last, Arrival::History));
                }
            }
        });
        self.inner.update(|state, events| {
            // A row the server sent unchanged keeps its Arc, so the open thread and
            // the rendered rows see the same chat and nothing repaints for no reason.
            let current: HashMap<&str, &Arc<Chat>> =
                state.chats.iter().map(|chat| (chat.guid.as_str(), chat)).collect();
            let mut seen: HashSet<String> = HashSet::with_capacity(chats.len());
            let mut next: Vec<Arc<Chat>> = Vec::with_capacity(chats.len().max(state.chats.len()));
            for chat in &chats {
                if !seen.insert(chat.guid.clone()) {
                    continue;
                }
                // Named now: the address book can have changed while the pages came in.
                let fresh = self.inner.with_prefs(&self.inner.named_chat(chat.clone()));
                match current.get(chat.guid.as_str()) {
                    Some(existing) if same_chat(existing, &fresh) => next.push((*existing).clone()),
                    // The socket brought a newer message while the list was on its way.
                    Some(existing)
                        if existing.last_activity > fresh.last_activity
                            && newest_before.get(&chat.guid)
                                != Some(&existing.last_message.as_ref().map(|message| message.guid.clone())) =>
                    {
                        let last_message = existing.last_message.clone();
                        next.push(Arc::new(Chat {
                            last_message,
                            last_activity: existing.last_activity,
                            unread: existing.unread,
                            ..fresh
                        }));
                    }
                    _ => next.push(Arc::new(fresh)),
                }
            }
            // A row the server no longer lists was deleted on the Mac, unless the
            // socket brought it in after the pass started. A list cut short by
            // `CHAT_LIMIT` says nothing about the rows past its end.
            for chat in &state.chats {
                if !seen.contains(&chat.guid) && (!complete || chat.last_activity > started_at) {
                    next.push(chat.clone());
                }
            }
            self.inner.replace_chats(state, events, next);
        });
        Ok(())
    }

    /// Puts the server's own list in the place of the one here. What happened up to it was never
    /// told, so every thread is paged again.
    fn replace_all(&self, chats: Vec<Chat>) {
        self.inner.note_on_mac(&chats);
        self.inner.update(|state, events| {
            let current: HashMap<&str, &Arc<Chat>> =
                state.chats.iter().map(|chat| (chat.guid.as_str(), chat)).collect();
            let next = chats
                .into_iter()
                .map(|chat| {
                    let existing = current.get(chat.guid.as_str()).copied();
                    let mut fresh = self.inner.with_prefs(&self.inner.named_chat(chat));
                    if let Some(existing) = existing {
                        keep_unsent(existing, &mut fresh);
                    }
                    existing.filter(|existing| same_chat(existing, &fresh)).cloned().unwrap_or_else(|| Arc::new(fresh))
                })
                .collect();
            self.inner.replace_chats(state, events, next);
        });
        self.repage_all();
    }

    /// Port of `selectChat`. Sets the selection synchronously, then marks read and pages unpaged members.
    pub async fn select_chat(&self, guid: Option<&str>) {
        let (chat_guid, previous) = {
            let state = self.inner.state.read();
            (guid.map(|guid| conversation_guid(&state.grouping, guid).to_owned()), state.selected_chat.clone())
        };
        if let Some(previous) = previous.filter(|previous| Some(previous) != chat_guid.as_ref()) {
            let store = self.clone();
            self.spawn(async move { store.stop_typing(&previous).await });
        }
        self.inner.update(|state, events| {
            if state.selected_chat != chat_guid {
                state.selected_chat = chat_guid.clone();
                push_event(events, StoreEvent::Selection);
            }
        });
        // The thread just left keeps only its recent rows.
        self.trim_messages();
        // Opening a thread reads nothing; `engage` does, once the thread is used.
        self.inner.private.lock().engaged = None;
        let Some(chat_guid) = chat_guid else { return };
        let store = self.clone();
        let focus_guid = chat_guid.clone();
        self.spawn(async move {
            store.refresh_focus(Some(&focus_guid), None).await;
        });
        // A chat the socket or the sweep touched holds a few recent rows and no page boundary yet; page it before showing it.
        let unpaged: Vec<String> = {
            let state = self.inner.state.read();
            conversation_members(&state.grouping, &chat_guid)
                .into_iter()
                .filter(|member| !state.reach.contains_key(member))
                .collect()
        };
        futures_util::future::join_all(unpaged.iter().map(|member| self.load_older(member, false))).await;
    }

    /// Port of `loadEarlier`: pages every member of the conversation back by one page.
    pub async fn load_earlier(&self, guid: &str) {
        let members = conversation_members(&self.inner.state.read().grouping, guid);
        futures_util::future::join_all(members.iter().map(|member| self.load_older(member, false))).await;
    }

    /// Port of `loadOlder`. `quiet` keeps a failure out of `error`.
    pub async fn load_older(&self, chat_guid: &str, quiet: bool) {
        let reach = self.inner.update(|state, events| {
            if state.loading.contains(chat_guid) {
                return None;
            }
            let reach = state.reach.get(chat_guid).copied();
            if reach == Some(Reach::Whole) {
                return None;
            }
            state.loading.insert(chat_guid.to_owned());
            push_event(events, StoreEvent::Thread(chat_guid.to_owned()));
            Some(reach)
        });
        let Some(reach) = reach else { return };
        let loaded = match reach {
            Some(Reach::From(oldest)) => self.load_before(chat_guid, oldest).await,
            _ => self.load_newest(chat_guid).await,
        };
        // A background page that fails is retried by the next pass; it has no business in front of the user.
        if let Err(error) = loaded
            && !quiet
        {
            self.inner.set_error(error.to_string());
        }
        self.inner.update(|state, events| {
            state.loading.remove(chat_guid);
            push_event(events, StoreEvent::Thread(chat_guid.to_owned()));
        });
    }

    /// The page behind `oldest`. It starts with that same millisecond, which can
    /// hold more messages than fit in a page, and paging by date never gets past those.
    async fn page_before(&self, chat_guid: &str, oldest: Millis) -> Result<Page<Message>, TransportError> {
        let limit = self.page_size();
        let mut items = Vec::new();
        let mut offset = 0;
        loop {
            let mut page = self
                .inner
                .transport
                .load_messages(chat_guid, LoadMessagesOptions { limit, before: Some(oldest + 1), offset })
                .await?;
            page.items.append(&mut items);
            items = page.items;
            if !page.has_more || items.first().is_some_and(|first| first.date < oldest) {
                return Ok(Page { items, has_more: page.has_more });
            }
            offset += limit;
        }
    }

    async fn load_before(&self, chat_guid: &str, oldest: Millis) -> Result<(), TransportError> {
        let request = PageRequest::new(self, chat_guid);
        let epoch = self.inner.private.lock().paging_epoch;
        let page = self.page_before(chat_guid, oldest).await?;
        let reach = match page.items.first() {
            Some(first) if page.has_more => Reach::From(first.date.min(oldest)),
            _ => Reach::Whole,
        };
        // Refused, the thread does not reach back to here any more: it is paged again from where it ends.
        request.commit(epoch, page.items, Some(oldest), |_| reach);
        Ok(())
    }

    /// What the server finds, under the names the rest of the app shows.
    pub async fn search_messages(
        &self,
        query: &str,
        filters: &crate::transport::SearchFilters,
    ) -> Result<Vec<Message>, TransportError> {
        let found = self.inner.transport.search_messages(query, filters).await?;
        Ok(found.into_iter().map(|message| self.inner.named_message(message)).collect())
    }

    pub fn apply_message(&self, message: Message, arrival: Arrival) {
        self.follow_up([self.inner.update(|state, events| self.inner.apply_message(state, events, message, arrival))]);
    }

    fn follow_up(&self, followups: impl IntoIterator<Item = Followup>) {
        let (mut read, mut fetch) = (BTreeSet::new(), BTreeSet::new());
        for followup in followups {
            read.extend(followup.read_receipt);
            fetch.extend(followup.fetch_chat);
        }
        for chat_guid in read {
            let store = self.clone();
            let meant = self.inner.marks(&self.inner.state.read());
            self.spawn(async move { store.send_read_receipt(&chat_guid, meant.as_ref()).await });
        }
        for chat_guid in fetch {
            let store = self.clone();
            self.spawn(async move {
                if let Ok(chat) = store.inner.transport.get_chat(&chat_guid).await {
                    store.upsert_chat(chat);
                }
            });
        }
    }

    /// Port of `setDraft`. Synchronous: the keystroke path. Typing indicator and draft sync are spawned.
    pub fn set_draft(&self, chat_guid: &str, text: &str) {
        let can_type = self.inner.update(|state, events| {
            if state.drafts.get(chat_guid).map(String::as_str) != Some(text) {
                state.drafts.insert(chat_guid.to_owned(), text.to_owned());
                push_event(events, StoreEvent::Draft(chat_guid.to_owned()));
            }
            state.capabilities.typing
        });
        self.schedule_draft_sync(chat_guid, text);
        if !can_type {
            return;
        }
        if text.is_empty() {
            let store = self.clone();
            let guid = chat_guid.to_owned();
            self.spawn(async move { store.stop_typing(&guid).await });
            return;
        }
        let start_typing = self.inner.private.lock().typing_sent.insert(chat_guid.to_owned());
        if start_typing {
            let store = self.clone();
            let guid = chat_guid.to_owned();
            self.spawn(async move {
                if store.inner.transport.set_typing(&guid, true).await.is_err() {
                    store.inner.private.lock().typing_sent.remove(&guid);
                }
            });
        }
        let store = self.clone();
        let guid = chat_guid.to_owned();
        let timer = self.spawn_task(async move {
            tokio::time::sleep(Duration::from_millis(TYPING_IDLE_MS)).await;
            store.stop_typing(&guid).await;
        });
        if let Some(previous) = self.inner.private.lock().typing_timers.insert(chat_guid.to_owned(), timer) {
            previous.abort();
        }
    }

    /// Debounces the draft into `prefs` and out to the agent, off for the demo transport.
    fn schedule_draft_sync(&self, chat_guid: &str, text: &str) {
        if self.inner.transport.kind() == TransportKind::Demo {
            return;
        }
        let store = self.clone();
        let guid = chat_guid.to_owned();
        let draft = text.to_owned();
        let timer = self.spawn_task(async move {
            tokio::time::sleep(Duration::from_millis(DRAFT_SYNC_DEBOUNCE_MS)).await;
            store.inner.private.lock().draft_sync_timers.remove(&guid);
            store.save_prefs(&guid, ChatPrefs { draft: Some(draft), ..ChatPrefs::default() });
        });
        let mut private = self.inner.private.lock();
        private.draft_edited_at.insert(chat_guid.to_owned(), now_ms());
        if let Some(previous) = private.draft_sync_timers.insert(chat_guid.to_owned(), timer) {
            previous.abort();
        }
    }

    /// Cancels a pending draft sync and, if the agent might still hold one, tells it the draft is gone.
    fn clear_draft_sync(&self, chat_guid: &str) {
        let synced = {
            let mut private = self.inner.private.lock();
            if let Some(timer) = private.draft_sync_timers.remove(chat_guid) {
                timer.abort();
            }
            private.draft_edited_at.remove(chat_guid);
            private.prefs.get(chat_guid).and_then(|prefs| prefs.draft.as_deref()).is_some_and(|draft| !draft.is_empty())
        };
        if self.inner.transport.kind() == TransportKind::Demo || !synced {
            return;
        }
        self.save_prefs(chat_guid, ChatPrefs { draft: Some(String::new()), ..ChatPrefs::default() });
    }

    async fn stop_typing(&self, chat_guid: &str) {
        {
            let mut private = self.inner.private.lock();
            if let Some(timer) = private.typing_timers.remove(chat_guid) {
                timer.abort();
            }
            if !private.typing_sent.contains(chat_guid) {
                return;
            }
        }
        // A stop the network lost stays owed, so the next idle timer or send tries again.
        if self.inner.transport.set_typing(chat_guid, false).await.is_ok() {
            self.inner.private.lock().typing_sent.remove(chat_guid);
        }
    }

    /// Port of `setReplyingTo`. Clears editing for the chat.
    pub fn set_replying_to(&self, chat_guid: &str, message_guid: Option<&str>) {
        self.inner.update(|state, events| {
            let before = (state.replying_to.get(chat_guid).cloned(), state.editing.get(chat_guid).cloned());
            set_or_remove(&mut state.replying_to, chat_guid, message_guid);
            state.editing.remove(chat_guid);
            if before != (state.replying_to.get(chat_guid).cloned(), None) {
                push_event(events, StoreEvent::ComposerMode(chat_guid.to_owned()));
            }
        });
    }

    /// Port of `setEditing`. Clears replying and loads the message text into the draft.
    pub fn set_editing(&self, chat_guid: &str, message_guid: Option<&str>) {
        self.inner.update(|state, events| {
            let text = message_guid
                .and_then(|guid| state.find_message(chat_guid, guid))
                .map(|message| message.text.clone())
                .unwrap_or_default();
            set_or_remove(&mut state.editing, chat_guid, message_guid);
            state.replying_to.remove(chat_guid);
            push_event(events, StoreEvent::ComposerMode(chat_guid.to_owned()));
            if state.drafts.get(chat_guid) != Some(&text) {
                state.drafts.insert(chat_guid.to_owned(), text);
                push_event(events, StoreEvent::Draft(chat_guid.to_owned()));
            }
        });
    }

    /// Clears the composer the way a send or a schedule does. Returns the message being edited, if any.
    fn clear_composer(&self, chat_guid: &str, clear_reply: bool) -> (Option<String>, Option<String>) {
        let cleared = self.inner.update(|state, events| {
            if state.drafts.get(chat_guid).is_some_and(|draft| !draft.is_empty()) {
                state.drafts.insert(chat_guid.to_owned(), String::new());
                push_event(events, StoreEvent::Draft(chat_guid.to_owned()));
            }
            let editing = state.editing.remove(chat_guid);
            let replying = if clear_reply && editing.is_none() { state.replying_to.remove(chat_guid) } else { None };
            if editing.is_some() || replying.is_some() {
                push_event(events, StoreEvent::ComposerMode(chat_guid.to_owned()));
            }
            (editing, replying)
        });
        self.clear_draft_sync(chat_guid);
        let store = self.clone();
        let guid = chat_guid.to_owned();
        self.spawn(async move { store.stop_typing(&guid).await });
        cleared
    }

    /// Port of `send`. Applies the optimistic row synchronously, then queues the send in the outbox.
    pub fn send(&self, chat_guid: &str, text: &str, effect: Option<&str>) {
        let body = text.trim();
        if body.is_empty() {
            return;
        }
        let (editing, reply_to) = self.clear_composer(chat_guid, true);
        if let Some(editing) = editing {
            let store = self.clone();
            let (guid, body) = (chat_guid.to_owned(), body.to_owned());
            self.spawn(async move { store.edit(&guid, &editing, &body).await });
            return;
        }
        let temp_guid = next_temp_guid();
        let service = self.inner.service_for(&self.inner.state.read(), chat_guid);
        let optimistic = Message {
            guid: temp_guid.clone(),
            temp_guid: Some(temp_guid.clone()),
            chat_guid: chat_guid.to_owned(),
            text: body.to_owned(),
            from_me: true,
            date: now_ms(),
            service,
            reply_to: reply_to.clone(),
            effect: effect.map(str::to_owned),
            ..Message::default()
        };
        self.enqueue(optimistic, Outgoing::Text { text: body.to_owned(), reply_to, effect: effect.map(str::to_owned) });
    }

    /// Port of `scheduleSend`.
    pub async fn schedule_send(&self, chat_guid: &str, text: &str, send_at: Millis) {
        let body = text.trim();
        if body.is_empty() {
            return;
        }
        self.clear_composer(chat_guid, false);
        self.inner.update(|state, events| {
            if state.replying_to.remove(chat_guid).is_some() {
                push_event(events, StoreEvent::ComposerMode(chat_guid.to_owned()));
            }
        });
        match async { self.inner.transport.schedule_text(self.clear().await?, chat_guid, body, send_at).await }.await {
            Ok(message) => self.inner.update(|state, events| {
                state.scheduled.push(message);
                push_event(events, StoreEvent::Scheduled);
            }),
            Err(error) => {
                self.inner.set_error(if may_have_arrived(&error) {
                    SCHEDULE_UNCONFIRMED.to_owned()
                } else {
                    format!("Not scheduled: {error}")
                });
                // Back in the composer, unless something else was typed there since.
                if self.inner.state.read().drafts.get(chat_guid).is_none_or(String::is_empty) {
                    self.set_draft(chat_guid, text);
                }
            }
        }
    }

    /// Port of `cancelScheduled`. Optimistic; restored with an error if the server refuses.
    pub async fn cancel_scheduled(&self, id: &str) {
        let previous = self.inner.update(|state, events| {
            let previous = state.scheduled.clone();
            state.scheduled.retain(|item| item.id != id);
            push_event(events, StoreEvent::Scheduled);
            previous
        });
        if let Err(error) = async { self.inner.transport.cancel_scheduled(self.clear().await?, id).await }.await {
            self.inner.update(|state, events| {
                state.scheduled = previous;
                state.error = Some(error.to_string());
                push_event(events, StoreEvent::Scheduled);
                push_event(events, StoreEvent::Error);
            });
        }
    }

    /// Port of `sendAttachment`. Optimistic row with `local_path` set, then the
    /// outbox. `size` is the picture's pixel size when the caller already knows
    /// it (a staged file whose header was read, a GIF the picker described), so
    /// the row paints at its final size from the first frame; the byte count,
    /// and the size when none was given, are read off the caller's thread and
    /// patched in.
    pub fn send_attachment(&self, chat_guid: &str, path: &Path, size: Option<crate::image::ImageSize>) {
        let (optimistic, send) = self.attachment_row(chat_guid, path, size);
        let temp_guid = optimistic.guid.clone();
        self.enqueue(optimistic, send);
        self.measure(chat_guid, temp_guid, path, size);
    }

    fn attachment_row(
        &self,
        chat_guid: &str,
        path: &Path,
        size: Option<crate::image::ImageSize>,
    ) -> (Message, Outgoing) {
        let temp_guid = next_temp_guid();
        let name =
            path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_else(|| "attachment".into());
        let service = self.inner.service_for(&self.inner.state.read(), chat_guid);
        let optimistic = Message {
            guid: temp_guid.clone(),
            temp_guid: Some(temp_guid.clone()),
            chat_guid: chat_guid.to_owned(),
            from_me: true,
            date: now_ms(),
            service,
            attachments: vec![Attachment {
                guid: temp_guid.clone(),
                name: name.clone(),
                mime: mime_for_path(path),
                bytes: 0,
                width: size.map(|size| size.width),
                height: size.map(|size| size.height),
                measured: size.is_some(),
                is_sticker: false,
                local_path: Some(path.to_owned()),
                hidden: false,
                duration_ms: None,
            }],
            ..Message::default()
        };
        (optimistic, Outgoing::Attachment { path: path.to_owned(), name })
    }

    fn measure(&self, chat_guid: &str, temp_guid: String, path: &Path, size: Option<crate::image::ImageSize>) {
        let store = self.clone();
        let (chat_guid, file) = (chat_guid.to_owned(), path.to_owned());
        let is_image = mime_for_path(path).starts_with("image/");
        self.spawn(async move {
            let bytes = tokio::fs::metadata(&file).await.map(|meta| meta.len()).unwrap_or(0);
            let measured =
                if size.is_none() && is_image { crate::image::image_size(&file.to_string_lossy()).await } else { None };
            store.set_optimistic_file(&chat_guid, &temp_guid, bytes, measured);
        });
    }

    /// Fills in the byte count, and the pixel size when it was not known at
    /// send time, of a queued attachment on the row and on the outbox copy a
    /// failure would put back. A row the server echo already replaced carries
    /// the server's own numbers and is left alone.
    fn set_optimistic_file(&self, chat_guid: &str, temp_guid: &str, bytes: u64, size: Option<crate::image::ImageSize>) {
        let patch = |attachment: &mut Attachment| {
            attachment.bytes = bytes;
            if let Some(size) = size {
                attachment.width = Some(size.width);
                attachment.height = Some(size.height);
                attachment.measured = true;
            }
        };
        self.inner.update(|state, events| {
            {
                let mut private = self.inner.private.lock();
                if let Some(item) = private.outbox.iter_mut().find(|item| item.temp_guid == temp_guid) {
                    item.optimistic.attachments.iter_mut().for_each(patch);
                }
            }
            let Some(row) = state.find_message(chat_guid, temp_guid).cloned() else { return };
            let mut next = (*row).clone();
            next.attachments.iter_mut().for_each(patch);
            self.inner.replace_message(state, events, next);
        });
    }

    fn enqueue(&self, optimistic: Message, send: Outgoing) {
        let temp_guid = optimistic.guid.clone();
        self.inner.update(|state, events| {
            let marks = self.inner.marks(state);
            self.inner.push_sends(state, events, vec![(optimistic, send)], marks);
        });
        self.send_queued(vec![temp_guid], false);
    }

    /// Puts sends that were just queued on disk, and then on their way.
    fn send_queued(&self, temp_guids: Vec<String>, again: bool) {
        let store = self.clone();
        self.spawn(async move {
            if let Err(error) = store.inner.save().await {
                let queued: Vec<OutboxItem> = {
                    let private = store.inner.private.lock();
                    let ours =
                        |item: &&OutboxItem| item.state == SendState::Queued && temp_guids.contains(&item.temp_guid);
                    private.outbox.iter().filter(ours).cloned().collect()
                };
                queued.iter().for_each(|queued| store.conclude(queued, SendState::unsaved(&error)));
            } else if again {
                for temp_guid in &temp_guids {
                    store.rebind(temp_guid).await;
                }
            }
            store.flush_outbox().await;
        });
    }

    /// Port of `pendingSends`: sends still waiting for the server.
    pub fn pending_sends(&self) -> usize {
        let private = self.inner.private.lock();
        private.outbox.iter().filter(|item| !item.state.over()).count()
    }

    /// One send at a time, in order. A send whose fate is not known holds back only its
    /// own chat, and the whole queue waits out a dropped connection.
    async fn flush_outbox(&self) {
        {
            let mut private = self.inner.private.lock();
            if private.flushing {
                self.inner.outbox_changed.notify_one();
                return;
            }
            private.flushing = true;
        }
        loop {
            match self.next_turn() {
                Turn::Prepare(item, path) => self.prepare(item, path),
                Turn::Send(item) => self.attempt(&item).await,
                Turn::Wait => self.inner.outbox_changed.notified().await,
                Turn::Rest => {
                    self.inner.outbox_rests.notify_waiters();
                    return;
                }
            }
        }
    }

    /// Only the oldest send of a chat can go. `Rest` gives up `flushing` under the locks it was
    /// decided under: whoever finds the flag set afterwards has a loop that will look again.
    fn next_turn(&self) -> Turn {
        let state = self.inner.state.read();
        let mut guard = self.inner.private.lock();
        let private = &mut *guard;
        let mut chats = HashSet::new();
        let oldest = private.outbox.iter().filter(|item| !item.state.over() && chats.insert(item.chat_guid.as_str()));
        let next: Vec<&OutboxItem> = oldest.filter(|item| item.state == SendState::Queued).collect();
        private.preparation.take_if(|preparation| !next.iter().any(|item| item.temp_guid == preparation.temp_guid));
        if self.stopped()
            || state.status != ConnectionStatus::Online
            || !private.outbox.iter().any(|item| item.state == SendState::Queued)
        {
            private.flushing = false;
            return Turn::Rest;
        }
        for item in next.into_iter().filter(|item| !item.rebinding && !private.deleting.contains(&item.chat_guid)) {
            match (&item.send, &private.preparation) {
                (Outgoing::Attachment { path, .. }, None) => return Turn::Prepare(item.clone(), path.clone()),
                (Outgoing::Attachment { .. }, Some(preparation))
                    if preparation.temp_guid != item.temp_guid || preparation.upload.is_none() => {}
                _ => return Turn::Send(item.clone()),
            }
        }
        Turn::Wait
    }

    async fn looks_the_same(&self, meant: Option<&ServerMarks>) -> TransportResult<Cleared> {
        crate::transport::looks_the_same(&*self.inner.transport, meant, |info| self.read_server(info)).await
    }

    /// Leave for something that was clicked just now, so meant for the server that is shown:
    /// the one that answered last, also when that was to refuse something else.
    async fn clear(&self) -> TransportResult<Cleared> {
        let meant = self.inner.marks(&self.inner.state.read());
        self.looks_the_same(meant.as_ref()).await
    }

    /// Makes a send that is tried again one for the server that is there now. Without an answer
    /// it stays one for the server last known, as if it were written now.
    async fn rebind(&self, temp_guid: &str) {
        let transport = &self.inner.transport;
        let here = async {
            let mac = async {
                match (transport.certificate(), transport.table()) {
                    (None, Some(table)) => {
                        table.latest_row().await.map(|RowCursor { row, guid }| Some(MacMark::Row { row, guid: guid? }))
                    }
                    (certificate, _) => {
                        Ok(certificate.map(|certificate| MacMark::Certificate { certificate: certificate.to_owned() }))
                    }
                }
            };
            let (info, mac) = tokio::try_join!(transport.server_info(), mac).ok()?;
            let account = info.account().cloned();
            self.read_server(info);
            Some(ServerMarks { account: account?, mac: mac? })
        };
        let here = if self.online() { here.await } else { None };
        let mut private = self.inner.private.lock();
        if let Some(queued) = private.outbox.iter_mut().find(|queued| queued.temp_guid == temp_guid) {
            queued.rebinding = false;
            queued.marks = here.or(queued.marks.take());
        }
    }

    /// Has the file of `item` read on a task of its own: a disk that hangs keeps only its own
    /// chat and the other attachments waiting, and not for ever.
    fn prepare(&self, item: OutboxItem, path: PathBuf) {
        let store = self.clone();
        let mut private = self.inner.private.lock();
        let temp_guid = item.temp_guid.clone();
        let task = self.spawn_task(async move {
            let read = tokio::time::timeout(PREPARE_LIMIT, store.inner.transport.prepare_attachment(&path)).await;
            match read.map_err(|_| FILE_SLOW.to_owned()).and_then(|read| read.map_err(|error| error.to_string())) {
                Ok(upload) => {
                    if let Some(preparation) = store
                        .inner
                        .private
                        .lock()
                        .preparation
                        .as_mut()
                        .filter(|preparation| preparation.temp_guid == item.temp_guid)
                    {
                        preparation.upload = Some(upload);
                    }
                }
                Err(why) => {
                    store.conclude(&item, SendState::never_left(why));
                    store.inner.save_soon();
                }
            }
            store.inner.outbox_changed.notify_one();
        });
        private.preparation = Some(Preparation { temp_guid, task, upload: None });
    }

    async fn attempt(&self, item: &OutboxItem) {
        let Some(begun) = self.begin_attempt(item) else { return };
        match self.clear_to_send(&begun).await {
            Ok(cleared) => self.dispatch(cleared, &begun).await,
            Err(end) => self.conclude(&begun, end),
        }
        self.inner.private.lock().in_flight = None;
        self.expire();
        self.inner.save_or_retry().await;
        let store = self.clone();
        self.spawn(async move { store.watch_deadlines().await });
    }

    fn begin_attempt(&self, item: &OutboxItem) -> Option<OutboxItem> {
        let epoch = self.inner.state.read().stream.as_ref().map(|point| point.epoch.clone());
        let mut private = self.inner.private.lock();
        let queued = private
            .outbox
            .iter_mut()
            .find(|queued| queued.temp_guid == item.temp_guid && queued.state == SendState::Queued)?;
        queued.epoch = epoch;
        queued.state = SendState::Attempted { deadline: now_ms() + item.send.patience().as_millis() as Millis };
        queued.writing = true;
        let begun = queued.clone();
        private.in_flight = Some(begun.temp_guid.clone());
        Some(begun)
    }

    /// Notes on disk that `begun` is about to leave, since a relaunch would take it for one
    /// that never did, and then has the server looked at. In that order: whatever takes time
    /// after that is time for the server to change, and the request itself still does. An error is where the send goes instead.
    async fn clear_to_send(&self, begun: &OutboxItem) -> Result<Cleared, SendState> {
        self.inner.save().await.map_err(|error| SendState::unsaved(&error))?;
        if !self.online() {
            return Err(SendState::Queued);
        }
        tokio::select! {
            biased;
            () = self.until_stopped() => Err(SendState::Queued),
            answer = self.looks_the_same(begun.marks.as_ref()) => answer.map_err(SendState::never_left),
        }
    }

    async fn dispatch(&self, cleared: Cleared, begun: &OutboxItem) {
        let upload = {
            let mut private = self.inner.private.lock();
            private
                .outbox
                .iter_mut()
                .filter(|queued| queued.temp_guid == begun.temp_guid)
                .for_each(|queued| queued.writing = false);
            private
                .preparation
                .take_if(|preparation| preparation.temp_guid == begun.temp_guid)
                .and_then(|mut preparation| preparation.upload.take())
        };
        let answer = self.run_send(cleared, begun, upload).await;
        self.take_answer(begun, answer);
    }

    /// Moves a send on by what the server says became of it, whichever way that came.
    fn take_answer(&self, begun: &OutboxItem, answer: TransportResult<Message>) {
        match answer {
            // An answer that names another send is about that one.
            Ok(sent) if sent.temp_guid.as_ref().is_some_and(|temp| *temp != begun.temp_guid) => {
                self.apply_message(sent, Arrival::Local);
            }
            Ok(sent) if self.claimed(begun, &sent) => {}
            Ok(sent) => self.settle_send(begun, sent),
            Err(TransportError::Unsent(error)) => self.conclude(begun, SendState::never_left(error)),
            Err(TransportError::Unconfirmed(error)) => {
                tracing::warn!("outbox: {}", scrub(error));
                self.conclude(begun, SendState::Unconfirmed);
            }
            Err(error) if may_have_arrived(&error) => tracing::warn!("outbox: {}", scrub(error)),
            Err(error) => self.conclude(begun, SendState::Failed { error: error.to_string(), attempted: true }),
        }
    }

    /// Whether another send already has `sent` as its message.
    fn claimed(&self, item: &OutboxItem, sent: &Message) -> bool {
        let state = self.inner.state.read();
        let rows = [&item.chat_guid, &sent.chat_guid]
            .into_iter()
            .filter_map(|chat_guid| state.messages.get(chat_guid))
            .flatten();
        rows.filter(|row| row.guid == sent.guid)
            .any(|row| row.temp_guid.as_ref().is_some_and(|temp| *temp != item.temp_guid))
    }

    /// Asks a server that keeps track of its sends about the ones whose answer was lost. Nothing is
    /// sent again. `all` takes in those nobody could say anything about before.
    async fn ask_outcomes(&self, all: bool) {
        let Some(certificate) = self.inner.transport.certificate() else { return };
        let here = MacMark::Certificate { certificate: certificate.to_owned() };
        let lost: Vec<OutboxItem> = {
            let private = self.inner.private.lock();
            let open = |item: &&OutboxItem| {
                !item.writing
                    && private.in_flight.as_ref() != Some(&item.temp_guid)
                    && item.marks.as_ref().is_some_and(|marks| marks.mac == here)
                    && (matches!(item.state, SendState::Attempted { .. })
                        || (all && item.state == SendState::Unconfirmed))
            };
            private.outbox.iter().filter(open).cloned().collect()
        };
        for item in &lost {
            if self.stopped() || !self.online() {
                return;
            }
            let answer =
                self.inner.transport.send_outcome(&item.temp_guid, item.epoch.as_deref(), item.optimistic.date).await;
            let settled = !matches!(answer, Err(TransportError::Queued(_) | TransportError::Network(_)));
            self.take_answer(item, answer);
            if settled {
                self.inner.save_soon();
            }
        }
    }

    /// Ends the sends the server has given up on too by now, connected or not. Says
    /// when to look again, unless there is nothing left to look at.
    fn expire(&self) -> Option<Duration> {
        let now = now_ms();
        let mut soonest: Option<Millis> = None;
        let overdue: Vec<OutboxItem> = {
            let mut guard = self.inner.private.lock();
            let private = &mut *guard;
            let mut overdue = Vec::new();
            for item in private.outbox.iter_mut().filter(|item| private.in_flight.as_ref() != Some(&item.temp_guid)) {
                item.clamp_deadline(now);
                let SendState::Attempted { deadline } = item.state else { continue };
                if deadline <= now {
                    overdue.push(item.clone());
                } else {
                    soonest = Some(soonest.map_or(deadline, |soonest| soonest.min(deadline)));
                }
            }
            if soonest.is_none() {
                private.watching = false;
            }
            overdue
        };
        for item in &overdue {
            self.conclude(item, SendState::Unconfirmed);
        }
        if !overdue.is_empty() {
            self.inner.save_soon();
        }
        soonest.map(|soonest| SEND_POLL.min(Duration::from_millis((soonest - now) as u64)))
    }

    async fn watch_deadlines(&self) {
        if std::mem::replace(&mut self.inner.private.lock().watching, true) {
            return;
        }
        loop {
            self.ask_outcomes(false).await;
            let Some(wait) = self.expire() else { return };
            self.pause(wait.as_millis() as u64).await;
            if self.stopped() {
                return;
            }
        }
    }

    fn settle_send(&self, item: &OutboxItem, mut sent: Message) {
        if let Outgoing::Attachment { path, .. } = &item.send {
            // A copy goes once it was sent. The server's is downloaded like any other then.
            let ours = !self.inner.is_copy(path);
            for attachment in sent.attachments.iter_mut().filter(|attachment| ours && attachment.local_path.is_none()) {
                attachment.local_path = Some(path.clone());
            }
        }
        self.apply_message(Message { temp_guid: Some(item.temp_guid.clone()), ..sent }, Arrival::Local);
        self.inner.private.lock().outbox.retain(|queued| queued.temp_guid != item.temp_guid);
        self.inner.let_go(&item.send);
    }

    /// Moves `item` on without a message in the thread, unless it moved on from the state
    /// it was read in. It stays in the outbox, and so on disk, for its row to be there
    /// after a relaunch.
    fn conclude(&self, item: &OutboxItem, end: SendState) {
        self.inner.update(|state, events| {
            let mut private = self.inner.private.lock();
            let Some(queued) = private
                .outbox
                .iter_mut()
                .find(|queued| queued.temp_guid == item.temp_guid && queued.state == item.state)
            else {
                return;
            };
            queued.state = end;
            let row = queued.row();
            drop(private);
            self.inner.apply_message(state, events, row, Arrival::Local);
        });
        self.inner.outbox_changed.notify_one();
    }

    async fn run_send(
        &self,
        cleared: Cleared,
        item: &OutboxItem,
        upload: Option<Upload>,
    ) -> Result<Message, TransportError> {
        let transport = &self.inner.transport;
        match &item.send {
            Outgoing::Text { text, reply_to, effect } => {
                let options = SendTextOptions {
                    reply_to: reply_to.clone(),
                    effect: effect.clone(),
                    subject: None,
                    temp_guid: Some(item.temp_guid.clone()),
                };
                transport.send_text(cleared, &item.chat_guid, text, options).await
            }
            Outgoing::Attachment { name, .. } => {
                let options = SendAttachmentOptions {
                    name: Some(name.clone()),
                    is_audio: false,
                    temp_guid: Some(item.temp_guid.clone()),
                };
                let upload = upload.ok_or_else(|| TransportError::Unsent("the file is not ready".into()))?;
                transport.send_attachment(cleared, &item.chat_guid, upload, options).await
            }
        }
    }

    /// Takes a message that failed to send out of the thread, once that is on disk: what the
    /// disk still has comes back with the next launch, and can be on its way by then.
    pub fn discard(&self, chat_guid: &str, message_guid: &str) {
        self.mark_discarded(message_guid, true);
        let (store, chat_guid, message_guid) = (self.clone(), chat_guid.to_owned(), message_guid.to_owned());
        self.spawn(async move {
            if let Err(error) = store.inner.save().await {
                store.mark_discarded(&message_guid, false);
                store.inner.set_error(format!("Not deleted: the change could not be saved ({error})"));
                return;
            }
            let Some(failed) =
                store.inner.update(|state, events| store.inner.take_failed(state, events, &chat_guid, &message_guid))
            else {
                return;
            };
            for path in failed.attachments.iter().filter_map(|attachment| attachment.local_path.clone()) {
                store.inner.let_go(&Outgoing::Attachment { path, name: String::new() });
            }
            // With no other row here, only the server knows what the chat is back to.
            let bare = store.inner.state.read().chat(&failed.chat_guid).is_some_and(|chat| chat.last_message.is_none());
            store.follow_up([Followup { fetch_chat: bare.then(|| failed.chat_guid.clone()), ..Followup::default() }]);
        });
    }

    fn mark_discarded(&self, temp_guid: &str, discarded: bool) {
        let mut private = self.inner.private.lock();
        private
            .outbox
            .iter_mut()
            .filter(|item| item.temp_guid == temp_guid && item.state.over())
            .for_each(|item| item.discarded = discarded);
    }

    /// Port of `retry`: drops the failed row and queues it again as a fresh
    /// optimistic row with the same text, reply and effect. The composer is not
    /// involved: what is being typed and replied to stays as it is.
    pub fn retry(&self, chat_guid: &str, message_guid: &str) {
        let temp_guid = next_temp_guid();
        // At once, or a write in between would hold neither the old one nor the new one.
        let queued = self.inner.update(|state, events| {
            let failed = self.inner.take_failed(state, events, chat_guid, message_guid)?;
            let send = match failed
                .attachments
                .first()
                .and_then(|attachment| attachment.local_path.clone().map(|path| (path, attachment.name.clone())))
            {
                Some((path, name)) => Outgoing::Attachment { path, name },
                None => Outgoing::Text {
                    text: failed.text.clone(),
                    reply_to: failed.reply_to.clone(),
                    effect: failed.effect.clone(),
                },
            };
            let mut optimistic = Message {
                guid: temp_guid.clone(),
                temp_guid: Some(temp_guid.clone()),
                date: now_ms(),
                error: None,
                unconfirmed: false,
                ..(*failed).clone()
            };
            for attachment in optimistic.attachments.iter_mut().filter(|attachment| attachment.guid == failed.guid) {
                attachment.guid = temp_guid.clone();
            }
            let marks = self.inner.marks(state);
            self.inner.push_sends(state, events, vec![(optimistic, send)], marks);
            self.inner.private.lock().outbox.back_mut()?.rebinding = true;
            Some(())
        });
        if queued.is_some() {
            self.send_queued(vec![temp_guid], true);
        }
    }

    fn find_message(&self, chat_guid: &str, message_guid: &str) -> Option<Arc<Message>> {
        self.inner.state.read().find_message(chat_guid, message_guid).cloned()
    }

    fn replace_message(&self, message: Message) {
        self.inner.update(|state, events| self.inner.replace_message(state, events, message));
    }

    /// Undoes an optimistic change and reports `error`. The message can have changed since, so
    /// `undo` takes back only what the action itself did to it.
    fn roll_back(&self, target: &Message, error: TransportError, undo: impl FnOnce(&mut Message)) {
        self.inner.update(|state, events| {
            if let Some(current) = state.find_message(&target.chat_guid, &target.guid).cloned() {
                let mut message = Arc::unwrap_or_clone(current);
                undo(&mut message);
                self.inner.replace_message(state, events, message);
            }
            state.error = Some(error.to_string());
            push_event(events, StoreEvent::Error);
        });
    }

    /// Port of `react`. Puts my tapback on a part of the message or takes it off, at once, and
    /// rolls back on failure. Nothing is sent when that is how it is already, or when the message
    /// or the server no longer takes it. One that was sent counts towards the quick row; one that
    /// was taken back does not.
    pub async fn react(&self, chat_guid: &str, message_guid: &str, kind: TapbackKind, options: ReactOptions) {
        let (remove, part, emoji) = (options.remove, options.part_index.unwrap_or(0), options.emoji.clone());
        let is_mine = move |item: &Tapback| item.from_me && item.part == part;
        let placed = format!("{TEMP_TAPBACK}{}", next_temp_guid());
        // Looked at and changed under one lock: of two that ask for the same, one is sent.
        let changed = self.inner.update(|state, events| {
            let target = state.find_message(chat_guid, message_guid)?.clone();
            let before = target.tapbacks.iter().position(is_mine);
            let there = before.is_some_and(|at| target.tapbacks[at].kind == kind && target.tapbacks[at].emoji == emoji);
            if there != remove || !takes_reaction(&target, kind, &state.capabilities) {
                return None;
            }
            let mut tapbacks: Vec<Tapback> = target.tapbacks.iter().filter(|item| !is_mine(item)).cloned().collect();
            if !remove {
                tapbacks.push(Tapback {
                    guid: placed.clone(),
                    kind,
                    emoji: emoji.clone(),
                    from_me: true,
                    sender: None,
                    part,
                });
            }
            self.inner.replace_message(state, events, Message { tapbacks, ..(*target).clone() });
            Some((target, before))
        });
        let Some((target, before)) = changed else { return };
        if let Err(error) = async {
            self.inner.transport.react(self.clear().await?, &target.chat_guid, message_guid, kind, options).await
        }
        .await
        {
            self.roll_back(&target, error, |message| {
                // Whatever took the place of this change since is newer than it.
                let now = message.tapbacks.iter().position(is_mine);
                if now.map(|at| message.tapbacks[at].guid.as_str()) != (!remove).then_some(placed.as_str()) {
                    return;
                }
                if let Some(at) = now {
                    message.tapbacks.remove(at);
                }
                if let Some(at) = before {
                    message.tapbacks.insert(at.min(message.tapbacks.len()), target.tapbacks[at].clone());
                }
            });
        } else if !remove {
            self.count_reaction(tapback_glyph(kind, emoji.as_deref()));
        }
    }

    fn count_reaction(&self, glyph: &str) {
        let counts = self.inner.update(|state, _| {
            let count = state.reaction_counts.entry(glyph.to_owned()).or_default();
            *count = count.saturating_add(1);
            state.reaction_counts.clone()
        });
        if let Some(callback) = self.inner.options.on_reaction_counts_change.clone() {
            self.spawn(async move { callback(&counts) });
        }
    }

    /// Port of `edit`. backwardsCompatText is `Edited to “<text>”`.
    pub async fn edit(&self, chat_guid: &str, message_guid: &str, text: &str) {
        let Some(target) = self.find_message(chat_guid, message_guid) else { return };
        let edited = Some(now_ms());
        self.replace_message(Message { text: text.to_owned(), date_edited: edited, ..(*target).clone() });
        let options =
            EditOptions { part_index: None, backwards_compat_text: Some(format!("Edited to \u{201C}{text}\u{201D}")) };
        match async {
            self.inner.transport.edit_message(self.clear().await?, &target.chat_guid, message_guid, text, options).await
        }
        .await
        {
            Ok(updated) => self.apply_message(updated, Arrival::Local),
            Err(error) => self.roll_back(&target, error, |message| {
                if message.text == text && message.date_edited == edited {
                    (message.text, message.date_edited) = (target.text.clone(), target.date_edited);
                }
            }),
        }
    }

    /// Port of `unsend`.
    pub async fn unsend(&self, chat_guid: &str, message_guid: &str) {
        let Some(target) = self.find_message(chat_guid, message_guid) else { return };
        let retracted = Some(now_ms());
        self.replace_message(Message { date_retracted: retracted, ..(*target).clone() });
        if let Err(error) = async {
            self.inner.transport.unsend_message(self.clear().await?, &target.chat_guid, message_guid, None).await
        }
        .await
        {
            self.roll_back(&target, error, |message| {
                message.date_retracted = message.date_retracted.filter(|at| Some(*at) != retracted)
            });
        }
    }

    /// Port of `notifySilenced`: iMessage's "Notify Anyway".
    pub async fn notify_silenced(&self, chat_guid: &str, message_guid: &str) {
        let Some(target) = self.find_message(chat_guid, message_guid) else { return };
        self.replace_message(Message { notified: Some(true), ..(*target).clone() });
        if let Err(error) =
            async { self.inner.transport.notify_silenced(self.clear().await?, &target.chat_guid, message_guid).await }
                .await
        {
            self.roll_back(&target, error, |message| message.notified = target.notified);
        }
    }

    /// Clears the unread dot on every member at once. Returns the members that were unread, which are owed a receipt.
    fn clear_unread(&self, chat_guid: &str) -> Vec<String> {
        self.inner.update(|state, events| {
            let mut unread = Vec::new();
            let now = now_ms();
            for member in conversation_members(&state.grouping, chat_guid) {
                let Some(chat) = state.chat(&member) else { continue };
                // The Mac's clock can run ahead of this one, so the newest message's own date counts too.
                let read_at = chat.last_message.as_ref().map_or(now, |message| message.date.max(now));
                {
                    let mut private = self.inner.private.lock();
                    private.forced_unread.remove(&member);
                    private.read_locally.insert(member.clone(), read_at);
                }
                if !chat.unread {
                    continue;
                }
                self.inner.patch_chat(state, events, &member, |chat| chat.unread = false);
                unread.push(member);
            }
            unread
        })
    }

    /// A click, scroll or keystroke in the open thread or its composer. Reads
    /// the conversation and keeps reading what arrives in it for `ENGAGED_FOR`.
    pub fn engage(&self, chat_guid: &str) {
        let (primary, unread) = {
            let state = self.inner.state.read();
            let primary = conversation_guid(&state.grouping, chat_guid).to_owned();
            let unread = conversation_members(&state.grouping, &primary)
                .iter()
                .any(|member| state.chat(member).is_some_and(|chat| chat.unread));
            (primary, unread)
        };
        self.inner.private.lock().engaged = Some((primary.clone(), tokio::time::Instant::now()));
        if unread {
            let store = self.clone();
            self.spawn(async move { store.mark_read(&primary).await });
        }
    }

    /// The window lost focus: nothing is being read any more.
    pub fn disengage(&self) {
        self.inner.private.lock().engaged = None;
    }

    /// Every member, receipts only where the chat allows them.
    pub async fn mark_read(&self, chat_guid: &str) {
        // Taken once: a refusal for the first chat makes the server that is there now the one shown.
        let meant = self.inner.marks(&self.inner.state.read());
        for member in self.clear_unread(chat_guid) {
            self.send_read_receipt(&member, meant.as_ref()).await;
        }
    }

    /// "Read without receipts" keeps the dot logic but skips the network call, so the other side never learns.
    async fn send_read_receipt(&self, chat_guid: &str, meant: Option<&ServerMarks>) {
        let (primary, capable) = {
            let state = self.inner.state.read();
            (conversation_guid(&state.grouping, chat_guid).to_owned(), state.capabilities.read_receipts)
        };
        let wanted =
            self.inner.private.lock().prefs.get(&primary).and_then(|prefs| prefs.read_receipts).unwrap_or(true);
        if !wanted || !capable {
            return;
        }
        if let Ok(cleared) = self.looks_the_same(meant).await {
            let _ = self.inner.transport.mark_read(cleared, chat_guid).await;
        }
    }

    /// Port of `markUnread`. The dot is forced locally because the Mac leaves `dateRead` alone.
    pub async fn mark_unread(&self, chat_guid: &str) {
        let capable = self.inner.update(|state, events| {
            {
                let mut private = self.inner.private.lock();
                private.forced_unread.insert(chat_guid.to_owned());
                private.read_locally.remove(chat_guid);
            }
            self.inner.patch_chat(state, events, chat_guid, |chat| chat.unread = true);
            state.capabilities.mark_unread
        });
        if capable && let Ok(cleared) = self.clear().await {
            let _ = self.inner.transport.mark_unread(cleared, chat_guid).await;
        }
    }

    fn toggle_pref(&self, chat_guid: &str, flip: impl FnOnce(&Chat) -> ChatPrefs) {
        let Some(chat) = self.inner.state.read().chat(chat_guid).cloned() else { return };
        let patch = flip(&chat);
        self.save_prefs(chat_guid, patch);
        self.inner.update(|state, events| {
            let fresh = self.inner.with_prefs(&chat);
            self.inner.patch_chat(state, events, chat_guid, |row| {
                row.pinned = fresh.pinned;
                row.muted = fresh.muted;
                row.read_receipts = fresh.read_receipts;
            });
        });
    }

    /// Port of `togglePin`.
    pub fn toggle_pin(&self, chat_guid: &str) {
        self.toggle_pref(chat_guid, |chat| ChatPrefs { pinned: Some(!chat.pinned), ..ChatPrefs::default() });
    }

    /// Port of `toggleMute`.
    pub fn toggle_mute(&self, chat_guid: &str) {
        self.toggle_pref(chat_guid, |chat| ChatPrefs { muted: Some(!chat.muted), ..ChatPrefs::default() });
    }

    /// Port of `toggleReadReceipts`.
    pub fn toggle_read_receipts(&self, chat_guid: &str) {
        self.toggle_pref(chat_guid, |chat| ChatPrefs {
            read_receipts: Some(!chat.read_receipts.unwrap_or(true)),
            ..ChatPrefs::default()
        });
    }

    fn notify_prefs_change(&self, prefs: HashMap<String, ChatPrefs>) {
        if let Some(callback) = self.inner.options.on_prefs_change.clone() {
            self.spawn(async move { callback(&prefs) });
        }
    }

    fn notify_gif_favorites_change(&self, favorites: HashMap<String, GifFavorite>) {
        if let Some(callback) = self.inner.options.on_gif_favorites_change.clone() {
            self.spawn(async move { callback(&favorites) });
        }
    }

    fn save_prefs(&self, chat_guid: &str, patch: ChatPrefs) {
        let now = now_ms();
        let prefs = {
            let mut private = self.inner.private.lock();
            let entry = private.prefs.entry(chat_guid.to_owned()).or_default();
            // A draft or a mute must not look like a pin change, or a chat pinned in Messages.app unpins itself the moment it is typed in.
            if patch.pinned.is_some() {
                entry.pinned = patch.pinned;
                entry.pinned_at = Some(now);
            }
            if patch.muted.is_some() {
                entry.muted = patch.muted;
            }
            if patch.read_receipts.is_some() {
                entry.read_receipts = patch.read_receipts;
            }
            if patch.draft.is_some() {
                entry.draft = patch.draft;
            }
            entry.updated_at = Some(now);
            private.prefs.clone()
        };
        self.notify_prefs_change(prefs);
        let store = self.clone();
        self.spawn(async move { store.sync_prefs().await });
    }

    /// Port of `toggleGifFavorite`. An unfavorite keeps a tombstone.
    pub fn toggle_gif_favorite(&self, gif: &Gif) {
        let favorites = self.inner.update(|state, events| {
            let was_favorite = state.gif_favorites.get(&gif.id).is_some_and(|entry| !entry.removed);
            state
                .gif_favorites
                .insert(gif.id.clone(), GifFavorite { gif: gif.clone(), updated_at: now_ms(), removed: was_favorite });
            push_event(events, StoreEvent::GifFavorites);
            state.gif_favorites.clone()
        });
        self.notify_gif_favorites_change(favorites);
        let store = self.clone();
        self.spawn(async move { store.sync_prefs().await });
    }

    /// Port of `syncPrefs`: pushes this client's entries, applies the merged set and the Mac's own pins.
    pub async fn sync_prefs(&self) {
        let Some(agent) = self.agent() else { return };
        let gifs = {
            let state = self.inner.state.read();
            if state.status != ConnectionStatus::Online {
                return;
            }
            state.gif_favorites.clone()
        };
        let mine: HashMap<String, ChatPrefs> = self
            .inner
            .private
            .lock()
            .prefs
            .iter()
            .filter(|(_, entry)| entry.updated_at.is_some())
            .map(|(guid, entry)| (guid.clone(), ChatPrefs { mac_pinned: None, mac_pinned_at: None, ..entry.clone() }))
            .collect();
        let answer = agent.sync_prefs(&mine, &gifs).await;
        if !self.is_agent(&agent) {
            return;
        }
        match answer {
            Ok(shared) => self.apply_shared_prefs(shared),
            Err(error) => tracing::warn!("prefs: {}", scrub(error)),
        }
    }

    fn apply_shared_prefs(&self, shared: SharedPrefs) {
        let pins: Vec<String> = {
            let state = self.inner.state.read();
            shared.mac_pinned.iter().filter_map(|identifier| chat_for_pin(&state, identifier)).collect()
        };
        // Pins made before sync existed carry no time. Once the Mac's own list is in, that list is the truth and they yield to it.
        let mac_list_known = shared.mac_pinned_at.is_some();
        let (changed, prefs, edited_at) = {
            let mut private = self.inner.private.lock();
            let mut next: HashMap<String, ChatPrefs> = HashMap::with_capacity(private.prefs.len());
            for (guid, entry) in &private.prefs {
                let mut entry = ChatPrefs { mac_pinned: None, mac_pinned_at: None, ..entry.clone() };
                if mac_list_known && entry.pinned == Some(true) && entry.updated_at.is_none() {
                    entry.pinned = None;
                }
                next.insert(guid.clone(), entry);
            }
            for (guid, entry) in &shared.chats {
                let local = next.entry(guid.clone()).or_default();
                if local.updated_at.is_none() || entry.updated_at.unwrap_or(0) > local.updated_at.unwrap_or(0) {
                    local.pinned = entry.pinned;
                    local.pinned_at = entry.pinned_at;
                    local.muted = entry.muted;
                    local.read_receipts = entry.read_receipts;
                    local.draft = entry.draft.clone();
                    local.updated_at = entry.updated_at;
                }
            }
            next.retain(|_, entry| *entry != ChatPrefs::default());
            for guid in &pins {
                let entry = next.entry(guid.clone()).or_default();
                entry.mac_pinned = Some(true);
                entry.mac_pinned_at = Some(shared.mac_pinned_at.unwrap_or(0));
            }
            let changed = next != private.prefs;
            private.prefs = next;
            (changed, private.prefs.clone(), private.draft_edited_at.clone())
        };
        if changed {
            self.notify_prefs_change(prefs.clone());
        }
        let incoming_gifs = shared.gifs.unwrap_or_default();
        let gif_favorites = self.inner.update(|state, events| {
            if changed {
                let next: Vec<Arc<Chat>> = state.chats.iter().map(|chat| self.inner.with_prefs_arc(chat)).collect();
                self.inner.set_chats(state, events, next);
            }
            // The draft that won the merge above still yields to text typed locally after its timestamp.
            for (guid, entry) in &prefs {
                let Some(draft) = &entry.draft else { continue };
                let current = state.drafts.get(guid).map(String::as_str).unwrap_or("");
                if draft == current {
                    continue;
                }
                if !current.is_empty() && edited_at.get(guid).copied().unwrap_or(0) >= entry.updated_at.unwrap_or(0) {
                    continue;
                }
                state.drafts.insert(guid.clone(), draft.clone());
                push_event(events, StoreEvent::Draft(guid.clone()));
            }
            // An agent that predates this feature answers with no `gifs` field at all.
            let merged = merge_gif_favorites(&state.gif_favorites, &incoming_gifs);
            if merged == state.gif_favorites {
                return None;
            }
            state.gif_favorites = merged;
            push_event(events, StoreEvent::GifFavorites);
            Some(state.gif_favorites.clone())
        });
        if let Some(favorites) = gif_favorites {
            self.notify_gif_favorites_change(favorites);
        }
    }

    /// Port of `deleteChat`. One request, for a click made while there is a connection. The
    /// chat goes once the server says that it did. After anything else it stays, and the
    /// server's next list says whether it still exists.
    pub async fn delete_chat(&self, chat_guid: &str) {
        if self.inner.state.read().chat(chat_guid).is_none()
            || !self.inner.private.lock().deleting.insert(chat_guid.to_owned())
        {
            return;
        }
        let answer = tokio::select! {
            biased;
            () = self.until_stopped() => None,
            answer = self.ask_deletion(chat_guid) => Some(answer),
        };
        match answer {
            Some(Ok(())) => {
                self.forget_chat(chat_guid);
                self.inner.save_or_retry().await;
            }
            Some(Err(error)) => self.inner.set_error(error),
            None => {}
        }
        self.inner.private.lock().deleting.remove(chat_guid);
        self.inner.outbox_changed.notify_one();
    }

    async fn ask_deletion(&self, chat_guid: &str) -> Result<(), String> {
        self.may_delete(chat_guid)?;
        let cleared = self.clear().await.map_err(|why| format!("Not deleted: {why}"))?;
        self.may_delete(chat_guid)?;
        self.inner.transport.delete_chat(cleared, chat_guid).await.map_err(|error| {
            if may_have_arrived(&error) { DELETE_UNCONFIRMED.to_owned() } else { format!("Not deleted: {error}") }
        })
    }

    fn may_delete(&self, chat_guid: &str) -> Result<(), String> {
        if self.inner.private.lock().outbox.iter().any(|item| item.chat_guid == chat_guid) {
            return Err(DELETE_UNSENT.to_owned());
        }
        if self.online() { Ok(()) } else { Err(DELETE_OFFLINE.to_owned()) }
    }

    /// Takes a chat the Mac deleted out of the list, with everything keyed on it: that
    /// would otherwise stay for the life of the process.
    fn forget_chat(&self, chat_guid: &str) {
        self.inner.update(|state, events| {
            let next: Vec<Arc<Chat>> = state.chats.iter().filter(|chat| chat.guid != chat_guid).cloned().collect();
            // What was written here since the request keeps the chat, and only that.
            if let Some(rows) = state.messages.get_mut(chat_guid) {
                rows.retain(|row| row.local());
            }
            state.reach.remove(chat_guid);
            self.inner.replace_chats(state, events, next);
            state.loading.remove(chat_guid);
            if state.typing.remove(chat_guid) {
                push_event(events, StoreEvent::Typing(chat_guid.to_owned()));
            }
            if state.drafts.remove(chat_guid).is_some() {
                push_event(events, StoreEvent::Draft(chat_guid.to_owned()));
            }
            if state.replying_to.remove(chat_guid).is_some() | state.editing.remove(chat_guid).is_some() {
                push_event(events, StoreEvent::ComposerMode(chat_guid.to_owned()));
            }
            push_event(events, StoreEvent::Thread(chat_guid.to_owned()));
        });
    }

    /// Port of `exportConversation`: pages up to 2000 messages, writes Markdown to Downloads, opens it.
    pub async fn export_conversation(&self, chat_guid: &str) {
        let primary = self.inner.update(|state, events| {
            if state.exporting_chat.is_some() {
                return None;
            }
            let primary = conversation_guid(&state.grouping, chat_guid).to_owned();
            state.exporting_chat = Some(primary.clone());
            push_event(events, StoreEvent::Exporting);
            Some(primary)
        });
        let Some(primary) = primary else { return };
        loop {
            let (more, count) = {
                let state = self.inner.state.read();
                (conversation_has_older(&state, &primary), conversation_messages(&state, &primary).len())
            };
            if !more || count >= EXPORT_MAX_MESSAGES {
                break;
            }
            self.load_earlier(&primary).await;
            let after = conversation_messages(&self.inner.state.read(), &primary).len();
            if after == count && conversation_has_older(&self.inner.state.read(), &primary) {
                // A page that failed would loop here forever; export what is in.
                break;
            }
        }
        let snapshot = {
            let state = self.inner.state.read();
            state
                .chat(&primary)
                .cloned()
                .map(|chat| (chat, conversation_handles(&state, &primary), conversation_messages(&state, &primary)))
        };
        if let Some((chat, handles, messages)) = snapshot {
            match crate::export::write_conversation_export(&chat, &handles, &messages).await {
                Ok(path) => crate::open::open_external(&path.to_string_lossy()),
                Err(error) => self.inner.set_error(error.to_string()),
            }
        }
        self.inner.update(|state, events| {
            state.exporting_chat = None;
            push_event(events, StoreEvent::Exporting);
        });
    }

    /// The message of New Message that the run before could not hand over, to be shown there.
    pub fn unsent_message(&self) -> Option<NewMessage> {
        let message = self.inner.new_message.as_ref()?.read()?;
        let queued = |file: &PathBuf| {
            let private = self.inner.private.lock();
            private.outbox.iter().any(|item| matches!(&item.send, Outgoing::Attachment { path, .. } if path == file))
        };
        (!message.files.iter().any(queued)).then_some(message)
    }

    /// Keeps a change to a message that did not start its conversation, and answers with what is
    /// kept: its files are copies. None when it changed again meanwhile.
    pub fn keep_new_message(
        &self,
        message: NewMessage,
    ) -> impl Future<Output = std::io::Result<Option<NewMessage>>> + Send + 'static {
        let (inner, starting) = (self.inner.clone(), Starting::begin(&self.inner));
        let turn = inner.new_message.as_ref().map(Keeper::turn);
        async move {
            let _starting = starting;
            match (&inner.new_message, turn) {
                (Some(keeper), Some(turn)) => keeper.keep(turn, message).await,
                _ => Ok(Some(message)),
            }
        }
    }

    pub fn discard_new_message(&self) {
        let (inner, starting) = (self.inner.clone(), Starting::begin(&self.inner));
        let turn = inner.new_message.as_ref().map(Keeper::turn);
        self.spawn(async move {
            let _starting = starting;
            if let (Some(keeper), Some(turn)) = (&inner.new_message, turn) {
                keeper.discard(turn).await;
            }
        });
    }

    /// Port of `createChat`. Sets `error` and returns it on failure so the new-chat screen stays open.
    /// The server starts a conversation with a text alone, so the files are queued once it answered
    /// with the conversation, and never without that. Counts as under way from the call on, for
    /// `stop` to wait for what it writes.
    pub fn create_chat(&self, message: NewMessage) -> impl Future<Output = Result<(), NotStarted>> + Send + 'static {
        let (store, starting) = (self.clone(), Starting::begin(&self.inner));
        async move {
            let guid = store.start_chat(message).await.inspect_err(|not| store.inner.set_error(not.why.clone()))?;
            drop(starting);
            store.select_chat(Some(&guid)).await;
            Ok(())
        }
    }

    async fn start_chat(&self, message: NewMessage) -> Result<String, NotStarted> {
        let asked_before = message.asked;
        // The record of the one before goes once its files are on disk elsewhere.
        if self.inner.new_message.as_ref().is_some_and(|keeper| keeper.handed().is_some()) {
            self.inner.save_or_retry().await;
        }
        let kept = NewMessage { asked: true, ..message.clone() };
        let (turn, kept) = match self.write_down(kept).await {
            Ok(kept) => kept,
            Err(error) => return Err(NotStarted { message, why: format!("Not sent: {error}") }),
        };
        let meant = self.inner.marks(&self.inner.state.read());
        let created = async {
            let closing = || TransportError::Unsent("Messages is closing".to_owned());
            let cleared = tokio::select! {
                biased;
                () = self.until_stopped() => return Err(closing()),
                cleared = self.looks_the_same(meant.as_ref()) => cleared?,
            };
            if self.stopped() {
                return Err(closing());
            }
            let addresses: Vec<String> = kept.recipients.iter().map(|to| to.address.clone()).collect();
            self.inner.transport.create_chat(cleared, &addresses, &kept.text, None).await
        };
        let unconfirmed = |message| Err(NotStarted { message, why: SEND_UNCONFIRMED.to_owned() });
        let chat = match created.await {
            Ok(chat) => chat,
            Err(error) if may_have_arrived(&error) => return unconfirmed(kept),
            Err(error) => {
                let why = format!("Not sent: {error}");
                let message = NewMessage { asked: asked_before, ..kept };
                // Unwritten it is only shown with a doubt too many after a relaunch.
                if let Err(error) = self.write_down(message.clone()).await {
                    tracing::warn!("new message: {}", scrub(error));
                }
                return Err(NotStarted { message, why });
            }
        };
        let guid = chat.guid.clone();
        // The conversation is on a server that this store no longer sends to.
        if !kept.files.is_empty() && !self.takes_files_for(meant.as_ref()) {
            return unconfirmed(kept);
        }
        self.upsert_chat(chat);
        if kept.files.is_empty() {
            if let Some(keeper) = &self.inner.new_message {
                keeper.release(turn).await;
            }
        } else if !self.hand_over(&guid, &kept.files, meant, turn) {
            return unconfirmed(kept);
        }
        Ok(guid)
    }

    async fn write_down(&self, message: NewMessage) -> std::io::Result<(u64, NewMessage)> {
        let Some(keeper) = &self.inner.new_message else { return Ok((0, message)) };
        let turn = keeper.turn();
        let kept = keeper.keep(turn, message).await?;
        kept.map(|kept| (turn, kept)).ok_or_else(|| std::io::Error::other("the message changed"))
    }

    fn takes_files_for(&self, meant: Option<&ServerMarks>) -> bool {
        !self.stopped() && self.inner.private.lock().account.as_ref() == meant.map(|marks| &marks.account)
    }

    /// Queues `files` for the conversation the server answered with, all of them or none, and all
    /// for the server that was looked at before it was asked.
    fn hand_over(&self, chat_guid: &str, files: &[PathBuf], meant: Option<ServerMarks>, turn: u64) -> bool {
        let sends: Vec<_> = files.iter().map(|file| self.attachment_row(chat_guid, file, None)).collect();
        let temp_guids: Vec<String> = sends.iter().map(|(row, _)| row.guid.clone()).collect();
        let queued = self.inner.update(|state, events| {
            // The account changes under this lock only.
            if !self.takes_files_for(meant.as_ref()) {
                return false;
            }
            self.inner.push_sends(state, events, sends, meant);
            if let Some(keeper) = &self.inner.new_message {
                keeper.hand_over(turn);
            }
            true
        });
        if queued {
            for (temp_guid, file) in temp_guids.iter().zip(files) {
                self.measure(chat_guid, temp_guid.clone(), file, None);
            }
            self.send_queued(temp_guids, false);
        }
        queued
    }

    fn upsert_chat(&self, chat: Chat) {
        let streams = self.inner.transport.table().is_none();
        if streams {
            self.inner.note_on_mac([&chat]);
            if chat.unread {
                // The Mac has the dot too now, and will say when it is gone.
                self.inner.private.lock().forced_unread.remove(&chat.guid);
            }
        }
        let chat = self.inner.named_chat(chat);
        self.inner.update(|state, events| {
            let mut fresh = self.inner.with_prefs(&chat);
            match state.chat(&chat.guid).cloned() {
                Some(existing) if streams => {
                    keep_unsent(&existing, &mut fresh);
                    self.inner.patch_chat(state, events, &chat.guid, |row| *row = fresh);
                }
                Some(existing) => {
                    // A chat event without its last message must not blank the row's preview.
                    if fresh.last_message.is_none() {
                        fresh.last_message = existing.last_message.clone();
                    }
                    fresh.last_activity = fresh.last_activity.max(existing.last_activity);
                    self.inner.patch_chat(state, events, &chat.guid, |row| *row = fresh);
                }
                None => {
                    let mut next = state.chats.clone();
                    next.push(Arc::new(fresh));
                    self.inner.set_chats(state, events, next);
                }
            }
        });
    }

    /// Optimistic chat edit: `apply` now, `undo` with the error if the server refuses.
    async fn chat_action<F>(
        &self,
        chat_guid: &str,
        apply: impl FnOnce(&mut Chat),
        undo: impl FnOnce(&mut Chat, &Chat),
        request: impl FnOnce(Cleared) -> F,
    ) where
        F: Future<Output = TransportResult<()>>,
    {
        let Some(before) = self.inner.state.read().chat(chat_guid).cloned() else { return };
        self.inner.update(|state, events| {
            self.inner.patch_chat(state, events, chat_guid, apply);
        });
        if let Err(error) = async { request(self.clear().await?).await }.await {
            self.inner.update(|state, events| {
                self.inner.patch_chat(state, events, chat_guid, |chat| undo(chat, &before));
                state.error = Some(error.to_string());
                push_event(events, StoreEvent::Error);
            });
        }
    }

    /// Port of `renameGroup`.
    pub async fn rename_group(&self, chat_guid: &str, name: &str) {
        let request = |cleared| self.inner.transport.rename_group(cleared, chat_guid, name);
        self.chat_action(
            chat_guid,
            |chat| chat.display_name = Some(name.to_owned()),
            |chat, before| chat.display_name = before.display_name.clone(),
            request,
        )
        .await;
    }

    /// Port of `addParticipant`. The list shows the new person right away; the server's chat event brings their name.
    pub async fn add_participant(&self, chat_guid: &str, address: &str) {
        if address.is_empty() {
            return;
        }
        let request = |cleared| self.inner.transport.add_participant(cleared, chat_guid, address);
        self.chat_action(
            chat_guid,
            |chat| {
                chat.participants.push(Handle {
                    address: address.to_owned(),
                    service: chat.service,
                    name: None,
                    avatar: None,
                })
            },
            |chat, before| chat.participants = before.participants.clone(),
            request,
        )
        .await;
    }

    /// Port of `removeParticipant`.
    pub async fn remove_participant(&self, chat_guid: &str, address: &str) {
        let request = |cleared| self.inner.transport.remove_participant(cleared, chat_guid, address);
        self.chat_action(
            chat_guid,
            |chat| chat.participants.retain(|item| item.address != address),
            |chat, before| chat.participants = before.participants.clone(),
            request,
        )
        .await;
    }

    /// Port of `leaveGroup`.
    pub async fn leave_group(&self, chat_guid: &str) {
        if let Err(error) = async { self.inner.transport.leave_group(self.clear().await?, chat_guid).await }.await {
            self.inner.set_error(error.to_string());
        }
    }

    fn set_facetime(&self, call: Option<FaceTimeCall>) {
        self.inner.update(|state, events| {
            if state.facetime != call {
                state.facetime = call;
                push_event(events, StoreEvent::FaceTime);
            }
        });
    }

    /// Port of `dismissFaceTime`.
    pub fn dismiss_facetime(&self) {
        self.set_facetime(None);
    }

    /// Port of `answerFaceTime`: answers on the Mac and opens the returned link.
    pub async fn answer_facetime(&self) {
        let call = self.inner.state.read().facetime.clone();
        let Some(call) = call.filter(|call| call.can_answer && call.status == FaceTimeCallStatus::Incoming) else {
            return;
        };
        self.set_facetime(Some(FaceTimeCall { status: FaceTimeCallStatus::Answering, ..call.clone() }));
        match async { self.inner.transport.answer_facetime(self.clear().await?, &call.call_uuid).await }.await {
            Ok(link) => {
                self.set_facetime(Some(FaceTimeCall {
                    status: FaceTimeCallStatus::Ready,
                    link: Some(link.clone()),
                    ..call
                }));
                crate::open::open_external(&link);
            }
            Err(error) => self.set_facetime(Some(FaceTimeCall {
                status: FaceTimeCallStatus::Failed,
                error: Some(error.to_string()),
                ..call
            })),
        }
    }

    /// Port of `declineFaceTime`.
    pub async fn decline_facetime(&self) {
        let call = self.inner.state.read().facetime.clone();
        self.set_facetime(None);
        if let Some(call) = call.filter(|call| call.can_answer)
            && let Ok(cleared) = self.clear().await
        {
            let _ = self.inner.transport.leave_facetime(cleared, &call.call_uuid).await;
        }
    }

    /// Port of `startFaceTime`: creates a link, sends it in the chat, opens it here.
    pub async fn start_facetime(&self, chat_guid: &str) {
        match async { self.inner.transport.create_facetime_link(self.clear().await?).await }.await {
            Ok(link) => {
                self.send(chat_guid, &link, None);
                crate::open::open_external(&link);
            }
            Err(error) => self.inner.set_error(error.to_string()),
        }
    }

    /// Shows an error of the frontend's own the way the store's are.
    pub fn report(&self, error: String) {
        self.inner.set_error(error);
    }

    /// Port of `clearError`.
    pub fn clear_error(&self) {
        self.inner.update(|state, events| {
            if state.error.take().is_some() {
                push_event(events, StoreEvent::Error);
            }
        });
    }

    /// Port of `attachmentSrc`: downloads, measures images from the header, stores `local_path`.
    pub async fn attachment_src(
        &self,
        chat_guid: &str,
        message_guid: &str,
        attachment_guid: &str,
        name: &str,
        mime: Option<&str>,
    ) -> Result<std::path::PathBuf, crate::transport::TransportError> {
        let current = self
            .find_message(chat_guid, message_guid)
            .and_then(|message| message.attachments.iter().find(|item| item.guid == attachment_guid).cloned());
        let options = AttachmentPathOptions {
            name: Some(name.to_owned()),
            mime: mime.map(str::to_owned),
            sticker: current.as_ref().is_some_and(|attachment| attachment.is_sticker),
        };
        let inner = Arc::downgrade(&self.inner);
        let guid = attachment_guid.to_owned();
        // BlueBubbles streams a file without saying how large it is. chat.db does.
        let size = current
            .as_ref()
            .map(|attachment| attachment.bytes)
            .filter(|bytes| *bytes > 0 && !may_be_converted(Some(name), mime));
        let progress: OnProgress = Arc::new(move |progress| {
            let Some(inner) = inner.upgrade() else { return };
            let progress = progress
                .map(|at| DownloadProgress { total: at.total.or(size.filter(|size| *size >= at.received)), ..at });
            inner.update(|state, events| {
                let before = match progress {
                    Some(progress) => state.downloads.insert(guid.clone(), progress),
                    None => state.downloads.remove(&guid),
                };
                if before != progress {
                    push_event(events, StoreEvent::Download(guid.clone()));
                }
            });
        });
        let local = self.inner.transport.attachment_path(attachment_guid, options, progress).await?;
        // chat.db often has no pixel size for an attachment, and the one the server
        // reports ignores EXIF orientation. The file header settles both.
        let is_image =
            current.as_ref().is_some_and(|attachment| mime.unwrap_or(&attachment.mime).starts_with("image/"));
        let size = if is_image { crate::image::image_size(&local.to_string_lossy()).await } else { None };
        self.inner.update(|state, events| {
            let Some(fresh) = state.find_message(chat_guid, message_guid).cloned() else { return };
            let mut next = (*fresh).clone();
            for attachment in next.attachments.iter_mut().filter(|item| item.guid == attachment_guid) {
                attachment.local_path = Some(local.clone());
                if let Some(size) = size {
                    attachment.width = Some(size.width);
                    attachment.height = Some(size.height);
                    attachment.measured = true;
                }
            }
            self.inner.replace_message(state, events, next);
        });
        Ok(local)
    }
}

fn set_or_remove(map: &mut HashMap<String, String>, key: &str, value: Option<&str>) {
    match value {
        Some(value) => {
            map.insert(key.to_owned(), value.to_owned());
        }
        None => {
            map.remove(key);
        }
    }
}

/// Private API events may name a chat with its old `iMessage;-;` prefix while chat.db on macOS 26 says `any;-;`. Match on the identifier.
fn resolve_chat_guid(state: &AppState, guid: &str) -> String {
    if state.chat(guid).is_some() {
        return guid.to_owned();
    }
    let identifier = match guid.find(';') {
        Some(first) => match guid[first + 1..].find(';') {
            Some(second) => &guid[first + 1 + second + 1..],
            None => guid,
        },
        None => guid,
    };
    let suffix = format!(";{identifier}");
    state
        .chats
        .iter()
        .find(|chat| chat.identifier == identifier || chat.guid.ends_with(&suffix))
        .map(|chat| chat.guid.clone())
        .unwrap_or_else(|| guid.to_owned())
}

/// The chat behind an entry of the Mac's pin list, resolved to its conversation's primary.
fn chat_for_pin(state: &AppState, identifier: &str) -> Option<String> {
    let found = chat_matching(state, identifier)?;
    Some(conversation_guid(&state.grouping, &found.guid).to_owned())
}

fn chat_matching<'a>(state: &'a AppState, identifier: &str) -> Option<&'a Arc<Chat>> {
    if let Some(chat) =
        state.chats.iter().find(|chat| chat.group_id.as_deref() == Some(identifier) || chat.guid == identifier)
    {
        return Some(chat);
    }
    if identifier.contains(';') {
        let guid = resolve_chat_guid(state, identifier);
        return state.chat(&guid);
    }
    let wanted = normalize_address(identifier);
    state.chats.iter().find(|chat| {
        !chat.is_group && chat.participants.iter().any(|handle| normalize_address(&handle.address) == wanted)
    })
}

impl Inner {
    /// Applies `mutate` under the write lock and sends the events it recorded
    /// once the lock is released, or at the end of the outermost batch.
    fn update<R>(&self, mutate: impl FnOnce(&mut AppState, &mut Vec<StoreEvent>) -> R) -> R {
        let mut events = Vec::new();
        let result = {
            let mut state = self.state.write();
            mutate(&mut state, &mut events)
        };
        if !events.is_empty() {
            self.publish(events);
        }
        result
    }

    /// Port of `batch`: folds every `update` inside `run` into one send per distinct event.
    fn batch<R>(&self, run: impl FnOnce() -> R) -> R {
        self.private.lock().batch_depth += 1;
        let result = run();
        let events = {
            let mut private = self.private.lock();
            private.batch_depth -= 1;
            if private.batch_depth == 0 { std::mem::take(&mut private.batched) } else { Vec::new() }
        };
        if !events.is_empty() {
            self.send(events);
        }
        result
    }

    fn publish(&self, events: Vec<StoreEvent>) {
        {
            let mut private = self.private.lock();
            if private.batch_depth > 0 {
                for event in events {
                    if matches!(event, StoreEvent::Incoming(_)) {
                        private.batched.push(event);
                    } else {
                        push_event(&mut private.batched, event);
                    }
                }
                return;
            }
        }
        self.send(events);
    }

    fn send(&self, events: Vec<StoreEvent>) {
        let cacheable = events.iter().any(StoreEvent::cacheable);
        for event in events {
            let _ = self.events.send(event);
        }
        if cacheable {
            self.schedule_cache();
        }
    }

    /// What there is to write, taken when it is written.
    fn snapshot(&self) -> Option<Snapshot> {
        let me = self.me.upgrade()?;
        Some(Box::new(move || {
            let state = me.state.read();
            let private = me.private.lock();
            let unplaced: HashSet<&str> =
                private.unplaced.iter().map(|waiting| waiting.message.guid.as_str()).collect();
            let announced =
                private.announced.order.iter().filter(|guid| !unplaced.contains(guid.as_str())).cloned().collect();
            let kept = snapshot_for_cache(
                &state,
                private.outbox.iter().filter(|item| !item.discarded).cloned().collect(),
                private.read_locally.clone(),
            );
            CachedState { server_account: private.account.clone(), announced, ..kept }
        }))
    }

    /// Everything on disk once this returns. Nothing to do before the cache was read:
    /// `restore` writes what came in until then.
    async fn save(&self) -> std::io::Result<()> {
        if !self.restored.load(Ordering::SeqCst) {
            return Ok(());
        }
        let (Some(cache), Some(snapshot)) = (&self.options.cache, self.snapshot()) else { return Ok(()) };
        // Read before the snapshot is taken, which then has the files in it.
        let handed = self.new_message.as_ref().and_then(|keeper| Some((keeper, keeper.handed()?)));
        cache.save(snapshot).await?;
        if let Some((keeper, turn)) = handed {
            keeper.release(turn).await;
        }
        Ok(())
    }

    fn is_copy(&self, path: &Path) -> bool {
        self.new_message.as_ref().is_some_and(|keeper| keeper.owns(path))
    }

    /// Removes the copy that `send` was sent from, once nothing on disk says that it still is to go.
    fn let_go(&self, send: &Outgoing) {
        let Outgoing::Attachment { path, .. } = send else { return };
        let Some(me) = self.me.upgrade().filter(|_| self.is_copy(path)) else { return };
        let copy = path.clone();
        self.runtime.spawn(async move {
            if me.save().await.is_err() {
                return;
            }
            let wanted = {
                let private = me.private.lock();
                private
                    .outbox
                    .iter()
                    .any(|item| matches!(&item.send, Outgoing::Attachment { path, .. } if *path == copy))
            };
            if let Some(keeper) = me.new_message.as_ref().filter(|_| !wanted) {
                keeper.let_go(copy).await;
            }
        });
    }

    /// `save` where a disk that lags behind cannot make a send go twice.
    async fn save_or_retry(&self) {
        if let Err(error) = self.save().await {
            tracing::warn!("outbox: {}", scrub(error));
            self.schedule_cache();
        }
    }

    fn save_soon(&self) {
        let Some(me) = self.me.upgrade().filter(|_| self.options.cache.is_some()) else { return };
        self.runtime.spawn(async move { me.save_or_retry().await });
    }

    /// What the server that is shown looks like, None unless all of it is known.
    fn marks(&self, state: &AppState) -> Option<ServerMarks> {
        let mac = match self.transport.certificate() {
            Some(certificate) => MacMark::Certificate { certificate: certificate.to_owned() },
            None => {
                let RowCursor { row, guid } = state.cursor.clone()?;
                MacMark::Row { row, guid: guid? }
            }
        };
        Some(ServerMarks { account: self.private.lock().account.clone()?, mac })
    }

    /// Queues `sends` for the server that `marks` tells, in one go.
    fn push_sends(
        &self,
        state: &mut AppState,
        events: &mut Vec<StoreEvent>,
        sends: Vec<(Message, Outgoing)>,
        marks: Option<ServerMarks>,
    ) {
        let rows: Vec<Message> = sends.iter().map(|(optimistic, _)| optimistic.clone()).collect();
        self.private.lock().outbox.extend(sends.into_iter().map(|(optimistic, send)| OutboxItem {
            chat_guid: optimistic.chat_guid.clone(),
            temp_guid: optimistic.guid.clone(),
            optimistic,
            send,
            state: SendState::Queued,
            marks: marks.clone(),
            epoch: None,
            writing: false,
            rebinding: false,
            discarded: false,
        }));
        for row in rows {
            self.apply_message(state, events, row, Arrival::Local);
        }
        self.list_unsent(state, events);
    }

    /// Puts sends that are not confirmed back on their rows and back in the queue, in
    /// front of what was written since the launch.
    fn restore_outbox(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, outbox: Vec<OutboxItem>) {
        let early = std::mem::take(&mut self.private.lock().outbox);
        let known = self.marks(state);
        let early = early.into_iter().map(|item| OutboxItem { marks: item.marks.or_else(|| known.clone()), ..item });
        for mut item in outbox.into_iter().chain(early) {
            let named = |row: &Arc<Message>| row.temp_guid.as_ref() == Some(&item.temp_guid);
            if item.confirmable() && state.messages.values().flatten().any(named) {
                continue;
            }
            item.clamp_deadline(now_ms());
            self.apply_message(state, events, item.row(), Arrival::Local);
            self.private.lock().outbox.push_back(item);
        }
        self.list_unsent(state, events);
    }

    /// The chats `listed` leaves out that have a send in the outbox. Without a row in the
    /// list nobody would see what becomes of the send, also not when this Mac or account
    /// has no such chat.
    fn unlisted(&self, state: &AppState, listed: &[Arc<Chat>]) -> Vec<Arc<Chat>> {
        let missing: Vec<OutboxItem> = {
            let private = self.private.lock();
            if private.outbox.is_empty() {
                return Vec::new();
            }
            let mut seen: HashSet<&str> = listed.iter().map(|chat| chat.guid.as_str()).collect();
            private.outbox.iter().filter(|item| seen.insert(item.chat_guid.as_str())).cloned().collect()
        };
        let row = |item: &OutboxItem| Arc::new(self.with_prefs(&self.named_chat(item.chat())));
        missing.iter().map(|item| state.chat(&item.chat_guid).cloned().unwrap_or_else(|| row(item))).collect()
    }

    fn list_unsent(&self, state: &mut AppState, events: &mut Vec<StoreEvent>) {
        if !self.unlisted(state, &state.chats).is_empty() {
            self.set_chats(state, events, state.chats.clone());
        }
    }

    fn take_failed(
        &self,
        state: &mut AppState,
        events: &mut Vec<StoreEvent>,
        chat_guid: &str,
        message_guid: &str,
    ) -> Option<Arc<Message>> {
        let failed = state.find_message(chat_guid, message_guid).filter(|message| message.error.is_some()).cloned()?;
        if let Some(list) = state.messages.get_mut(&failed.chat_guid) {
            list.retain(|item| item.guid != message_guid);
        }
        self.private.lock().outbox.retain(|item| item.temp_guid != message_guid);
        push_event(events, StoreEvent::Thread(failed.chat_guid.clone()));
        self.show_last(state, events, &failed.chat_guid, message_guid);
        Some(failed)
    }

    /// The row in the list goes back to the newest message there is, once `gone` is not.
    fn show_last(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, chat_guid: &str, gone: &str) {
        let last = state.messages.get(chat_guid).and_then(|list| list.last()).cloned();
        self.patch_chat(state, events, chat_guid, |row| {
            if row.last_message.as_ref().is_some_and(|last| last.guid == gone) {
                row.last_activity = last.as_ref().map_or(0, |last| last.date);
                row.last_message = last.map(|last| (*last).clone());
            }
        });
    }

    /// Takes out a message that was deleted on the Mac.
    fn remove_message(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, guid: &str) {
        {
            let mut private = self.private.lock();
            private.unplaced.retain(|waiting| waiting.message.guid != guid);
            for paging in private.paging.values_mut() {
                paging.held.retain(|held| held.guid != guid);
                paging.tell(guid);
            }
        }
        let of_list = state
            .chats
            .iter()
            .find(|chat| chat.last_message.as_ref().is_some_and(|last| last.guid == guid))
            .map(|chat| chat.guid.clone());
        let of_thread = state.messages.iter_mut().find_map(|(chat_guid, list)| {
            let at = list.iter().position(|row| row.guid == guid)?;
            list.remove(at);
            Some(chat_guid.clone())
        });
        if let Some(chat_guid) = &of_thread {
            push_event(events, StoreEvent::Thread(chat_guid.clone()));
        }
        if let Some(chat_guid) = of_list {
            self.show_last(state, events, &chat_guid, guid);
        }
    }

    fn schedule_cache(&self) {
        if !self.restored.load(Ordering::SeqCst) {
            return;
        }
        let (Some(cache), Some(snapshot)) = (&self.options.cache, self.snapshot()) else { return };
        let _entered = self.runtime.enter();
        cache.schedule(snapshot);
    }

    /// Whether the server names one of the sends in the outbox as `message`.
    fn awaits(&self, message: &Message) -> bool {
        message.temp_guid.as_ref().is_some_and(|temp| {
            self.private.lock().outbox.iter().any(|item| item.temp_guid == *temp && item.confirmable())
        })
    }

    fn set_error(&self, error: String) {
        self.update(|state, events| {
            state.error = Some(error);
            push_event(events, StoreEvent::Error);
        });
    }

    /// A page asked for before the address book changed lands after it with the
    /// old names, so every row is named again on its way in.
    fn named_message(&self, message: Message) -> Message {
        let directory = self.directory.read();
        if directory.is_empty() { message } else { directory.relabel_message(&message).unwrap_or(message) }
    }

    fn named_chat(&self, chat: Chat) -> Chat {
        let directory = self.directory.read();
        if directory.is_empty() { chat } else { directory.relabel_chat(&chat).unwrap_or(chat) }
    }

    /// Remembers what the Mac itself says about its chats: a row in the list has the prefs of here on top.
    fn note_on_mac<'a>(&self, chats: impl IntoIterator<Item = &'a Chat>) {
        self.private.lock().on_mac.extend(chats.into_iter().map(|chat| (chat.guid.clone(), (chat.pinned, chat.muted))));
    }

    fn with_prefs(&self, chat: &Chat) -> Chat {
        let private = self.private.lock();
        let prefs = private.prefs.get(&chat.guid);
        let on_mac = private.on_mac.get(&chat.guid).copied();
        Chat {
            // The transport's own pin (the demo's) stands until a pref says otherwise.
            pinned: match (prefs, on_mac) {
                (Some(ChatPrefs { pinned: None, mac_pinned: None, .. }) | None, Some((pinned, _))) => pinned,
                (Some(_), _) => is_pinned(prefs),
                (None, None) => chat.pinned,
            },
            muted: prefs.and_then(|prefs| prefs.muted).or(on_mac.map(|(_, muted)| muted)).unwrap_or(false),
            read_receipts: Some(prefs.and_then(|prefs| prefs.read_receipts).unwrap_or(true)),
            unread: (chat.unread && !read_here_covers(&private, chat)) || private.forced_unread.contains(&chat.guid),
            ..chat.clone()
        }
    }

    /// `with_prefs` that keeps the Arc when nothing changed.
    fn with_prefs_arc(&self, chat: &Arc<Chat>) -> Arc<Chat> {
        let fresh = self.with_prefs(chat);
        if fresh == **chat { chat.clone() } else { Arc::new(fresh) }
    }

    /// Rows found out of thread order. One in front of what its thread holds, or
    /// in a thread nobody paged, would leave a gap behind it; paging brings it,
    /// unless the page was asked for before the row was there: then it waits for that page.
    /// `arrival` is `CatchUp` for rows stored since the last pass, and `History` for
    /// ones that only changed: those were news when they were stored.
    fn apply_swept(
        &self,
        state: &mut AppState,
        events: &mut Vec<StoreEvent>,
        messages: Vec<Message>,
        arrival: Arrival,
    ) -> Vec<Followup> {
        let mut followups = Vec::new();
        for message in messages {
            if message.reaction.is_some()
                || (state.reach.contains_key(&message.chat_guid) && !state.before_window(&message))
            {
                followups.push(self.apply_message(state, events, message, arrival));
                continue;
            }
            // The thread waits for a page; the list does not.
            let newest = |last: &Message| last.guid != message.guid && last.date <= message.date;
            if arrival == Arrival::CatchUp
                && state.chat(&message.chat_guid).is_some_and(|chat| chat.last_message.as_ref().is_none_or(newest))
            {
                let read_receipt = self.show_newest(state, events, &self.named_message(message.clone()), true, arrival);
                followups.push(Followup { read_receipt, ..Followup::default() });
            }
            // Its row comes with a page, which is not where news comes from.
            if is_news(&self.private.lock(), &message, arrival, true, false) {
                self.announce(state, events, Arc::new(self.named_message(message.clone())), None, arrival);
            }
            if let Some(paging) = self.private.lock().paging.get_mut(&message.chat_guid) {
                paging.held.push(message);
            }
        }
        followups
    }

    /// `set_chats` with the server's own list: a chat that is gone takes its
    /// thread along. When it was open, the rest of its conversation takes over,
    /// or else the top of the list.
    fn replace_chats(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, next: Vec<Arc<Chat>>) {
        let before = state.chats.clone();
        let siblings = state
            .selected_chat
            .as_deref()
            .map(|selected| conversation_members(&state.grouping, selected))
            .unwrap_or_default();
        self.set_chats(state, events, next);
        let kept: HashSet<&str> = state.chats.iter().map(|chat| chat.guid.as_str()).collect();
        let gone: Vec<String> =
            before.iter().filter(|chat| !kept.contains(chat.guid.as_str())).map(|chat| chat.guid.clone()).collect();
        for chat_guid in gone {
            state.messages.remove(&chat_guid);
            state.reach.remove(&chat_guid);
            if state.selected_chat.as_ref() == Some(&chat_guid) {
                let heir = state.chats.iter().find(|chat| siblings.contains(&chat.guid)).or(state.chats.first());
                state.selected_chat = heir.map(|chat| conversation_guid(&state.grouping, &chat.guid).to_owned());
                push_event(events, StoreEvent::Selection);
            }
        }
    }

    /// Replaces the whole list, with what is `unlisted` in it: sorts it, reports rows whose Arc changed and whether
    /// membership or order did, then regroups.
    fn set_chats(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, mut next: Vec<Arc<Chat>>) {
        next.extend(self.unlisted(state, &next));
        sort_chats(&mut next);
        let same_order =
            next.len() == state.chats.len() && next.iter().zip(&state.chats).all(|(a, b)| a.guid == b.guid);
        if same_order {
            for (a, b) in next.iter().zip(&state.chats) {
                if !Arc::ptr_eq(a, b) {
                    push_event(events, StoreEvent::Chat(a.guid.clone()));
                }
            }
        } else {
            let before: HashMap<&str, &Arc<Chat>> = state.chats.iter().map(|chat| (chat.guid.as_str(), chat)).collect();
            for chat in &next {
                if before.get(chat.guid.as_str()).is_some_and(|old| !Arc::ptr_eq(old, chat)) {
                    push_event(events, StoreEvent::Chat(chat.guid.clone()));
                }
            }
            push_event(events, StoreEvent::ChatList);
        }
        state.chats = next;
        self.regroup(state, events);
        self.announce_placed(state, events);
    }

    /// Patches one row in place. Moves it only when its sort key changed, and
    /// regroups only when that can change a conversation's primary.
    fn patch_chat(
        &self,
        state: &mut AppState,
        events: &mut Vec<StoreEvent>,
        guid: &str,
        patch: impl FnOnce(&mut Chat),
    ) -> bool {
        let Some(index) = state.chats.iter().position(|chat| chat.guid == guid) else { return false };
        let old = &state.chats[index];
        let mut next = (**old).clone();
        patch(&mut next);
        if next == **old {
            return false;
        }
        let regroup = next.participants != old.participants
            || next.is_group != old.is_group
            || (next.last_activity != old.last_activity && state.grouping.primary_of.contains_key(guid));
        let resort = next.pinned != old.pinned || next.last_activity != old.last_activity;
        state.chats[index] = Arc::new(next);
        push_event(events, StoreEvent::Chat(guid.to_owned()));
        if resort {
            let in_order = (index == 0
                || chat_order(&state.chats[index - 1], &state.chats[index]) != CmpOrdering::Greater)
                && (index + 1 >= state.chats.len()
                    || chat_order(&state.chats[index], &state.chats[index + 1]) != CmpOrdering::Greater);
            if !in_order {
                let chat = state.chats.remove(index);
                let position = state.chats.partition_point(|item| chat_order(item, &chat) != CmpOrdering::Greater);
                state.chats.insert(position, chat);
                push_event(events, StoreEvent::ChatList);
            }
        }
        if regroup {
            self.regroup(state, events);
        }
        true
    }

    /// Names are part of every row, so the ones already here take those in `directory`.
    fn name_from(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, directory: ContactIndex) {
        for chat in state.chats.iter_mut() {
            if let Some(next) = directory.relabel_chat(chat) {
                push_event(events, StoreEvent::Chat(chat.guid.clone()));
                *chat = Arc::new(next);
            }
        }
        for (chat_guid, list) in state.messages.iter_mut() {
            for row in list.iter_mut() {
                if let Some(next) = directory.relabel_message(row) {
                    push_event(events, StoreEvent::Thread(chat_guid.clone()));
                    *row = Arc::new(next);
                }
            }
        }
        *self.directory.write() = Arc::new(directory);
    }

    fn regroup(&self, state: &mut AppState, events: &mut Vec<StoreEvent>) {
        let known = self.directory.read().clone();
        let contested = known.contest(state.chats.iter().map(|chat| &**chat));
        if contested != *known.contested() {
            self.name_from(state, events, known.with_contested(contested));
        }
        let directory = self.directory.read().clone();
        let grouping = group_chats(&state.chats, &directory);
        if grouping == state.grouping {
            return;
        }
        state.grouping = grouping;
        push_event(events, StoreEvent::ChatList);
        // The open thread follows its conversation when a newer member becomes the primary.
        if let Some(selected) = &state.selected_chat {
            let primary = conversation_guid(&state.grouping, selected).to_owned();
            if &primary != selected {
                state.selected_chat = Some(primary);
                push_event(events, StoreEvent::Selection);
            }
        }
    }

    /// The service the conversation is actually on: the latest message wins over the chat row, which macOS 26 no longer types.
    fn service_for(&self, state: &AppState, chat_guid: &str) -> Service {
        if let Some(message) = state
            .messages
            .get(chat_guid)
            .and_then(|list| list.iter().rev().find(|m| m.group_event.is_none() && m.reaction.is_none()))
        {
            return message.service;
        }
        state.chat(chat_guid).map(|chat| chat.service).unwrap_or_default()
    }

    /// Replaces the row with the same guid in the message's own chat, in place.
    fn replace_message(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, message: Message) {
        let Some(list) = state.messages.get_mut(&message.chat_guid) else { return };
        let Some(index) = list.iter().position(|item| item.guid == message.guid) else { return };
        if *list[index] == message {
            return;
        }
        let event = StoreEvent::Message { chat_guid: message.chat_guid.clone(), message_guid: message.guid.clone() };
        list[index] = Arc::new(message);
        push_event(events, event);
    }

    /// The server sends some reactions without their handle. In a one-to-one chat the only person it can be is the other participant.
    fn reaction_sender(&self, state: &AppState, message: &Message) -> Option<Handle> {
        if message.sender.is_some() || message.from_me {
            return message.sender.clone();
        }
        let chat = state.chat(&message.chat_guid)?;
        if !chat.is_group && chat.participants.len() == 1 { chat.participants.first().cloned() } else { None }
    }

    fn stash_reaction(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, message: &Message, arrival: Arrival) {
        let Some(reaction) = &message.reaction else { return };
        let target = state.find_message(&message.chat_guid, &reaction.target_guid).cloned();
        let sender = self.reaction_sender(state, message);
        let news = match arrival {
            Arrival::Socket => true,
            Arrival::Stored => now_ms() - message.date < LATE_NEWS_MS,
            Arrival::Replayed { stored_at } => now_ms() - stored_at < MISSED_NEWS_MS,
            _ => false,
        };
        if news && !message.from_me && !reaction.removed {
            self.announce(
                state,
                events,
                Arc::new(Message { sender: sender.clone(), ..message.clone() }),
                target.clone(),
                arrival,
            );
        }
        // On a stream this is only the news: the message brings its reactions itself.
        if arrival.streamed() {
            return;
        }
        match target {
            Some(target) => {
                let tapback = Tapback {
                    guid: message.guid.clone(),
                    kind: reaction.kind,
                    emoji: reaction.emoji.clone(),
                    from_me: message.from_me,
                    sender,
                    part: reaction.part,
                };
                let tapbacks = merge_tapback(&target.tapbacks, tapback, reaction.removed);
                self.replace_message(state, events, Message { tapbacks, ..(*target).clone() });
            }
            None => {
                let mut private = self.private.lock();
                let pending = private.pending_reactions.entry(reaction.target_guid.clone()).or_default();
                // Every pass reads the newest reactions again.
                pending.retain(|entry| entry.guid != message.guid);
                pending.push(PendingReaction {
                    guid: message.guid.clone(),
                    kind: reaction.kind,
                    emoji: reaction.emoji.clone(),
                    removed: reaction.removed,
                    from_me: message.from_me,
                    sender,
                    part: reaction.part,
                });
            }
        }
    }

    /// Every message is news once, also when nobody was to be told because its chat is muted.
    fn announce(
        &self,
        state: &AppState,
        events: &mut Vec<StoreEvent>,
        message: Arc<Message>,
        target: Option<Arc<Message>>,
        arrival: Arrival,
    ) {
        let mut private = self.private.lock();
        if !private.announced.insert(&message.guid) {
            return;
        }
        match state.chat(&message.chat_guid) {
            Some(chat) if !chat.muted && !private.replaying => {
                events.push(StoreEvent::Incoming(Incoming { chat: chat.clone(), message, target }))
            }
            Some(_) if !private.replaying => {}
            _ => {
                private.unplaced.push_back(Unplaced { message, target, arrival });
                if private.unplaced.len() > ANNOUNCED {
                    private.unplaced.pop_front();
                }
            }
        }
    }

    fn waiting_for(&self, chat_guid: &str) -> Vec<String> {
        self.private
            .lock()
            .unplaced
            .iter()
            .filter(|waiting| waiting.message.chat_guid == chat_guid)
            .map(|waiting| waiting.message.guid.clone())
            .collect()
    }

    /// Lets go of waiting news that `rows` show was read: itself, or by a later one that was read or that I wrote.
    fn drop_read<'a>(&self, rows: impl Iterator<Item = &'a Message> + Clone) {
        let read = |waiting: &Message| {
            rows.clone().any(|row| {
                row.chat_guid == waiting.chat_guid
                    && row.date >= waiting.date
                    && (row.from_me || row.date_read.is_some())
            })
        };
        self.private.lock().unplaced.retain(|waiting| !read(&waiting.message));
    }

    /// Announces what came in for a chat before the chat itself did, unless it is
    /// muted or was read since. The chat brings its own word on that: a later
    /// message that was read, or that I wrote, comes after reading the ones before it.
    fn announce_placed(&self, state: &AppState, events: &mut Vec<StoreEvent>) {
        let mut private = self.private.lock();
        if private.unplaced.is_empty() || private.replaying {
            return;
        }
        let (placed, unplaced) = std::mem::take(&mut private.unplaced)
            .into_iter()
            .partition(|waiting| state.chat(&waiting.message.chat_guid).is_some());
        private.unplaced = unplaced;
        let placed: VecDeque<_> = placed;
        for Unplaced { message, target, arrival } in placed {
            // It was young when it was found, which can be a while ago.
            if arrival == Arrival::CatchUp && !is_young(&message) {
                continue;
            }
            let last = state.chat(&message.chat_guid).and_then(|chat| chat.last_message.as_ref());
            let read = state.find_message(&message.chat_guid, &message.guid).is_some_and(|row| row.date_read.is_some())
                || last.is_some_and(|last| last.date >= message.date && (last.from_me || last.date_read.is_some()))
                || read_here(&private, &message);
            if let Some(chat) = state.chat(&message.chat_guid).filter(|chat| !chat.muted && !read) {
                events.push(StoreEvent::Incoming(Incoming { chat: chat.clone(), message, target }));
            }
        }
    }

    fn show_typing(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, chat_guid: &str, typing: bool) {
        let timer = if typing {
            self.me.upgrade().map(|inner| {
                let store = MessagesStore { inner };
                let guid = chat_guid.to_owned();
                self.runtime
                    .spawn(async move {
                        tokio::time::sleep(Duration::from_millis(TYPING_SHOWN_MAX_MS)).await;
                        store.inner.update(|state, events| store.inner.show_typing(state, events, &guid, false));
                    })
                    .abort_handle()
            })
        } else {
            None
        };
        {
            let mut private = self.private.lock();
            let previous = match timer {
                Some(timer) => private.typing_shown.insert(chat_guid.to_owned(), timer),
                None => private.typing_shown.remove(chat_guid),
            };
            if let Some(previous) = previous {
                previous.abort();
            }
        }
        if state.typing.contains(chat_guid) == typing {
            return;
        }
        if typing {
            state.typing.insert(chat_guid.to_owned());
        } else {
            state.typing.remove(chat_guid);
        }
        push_event(events, StoreEvent::Typing(chat_guid.to_owned()));
    }

    /// Whether someone is reading this conversation.
    fn in_view(&self, state: &AppState, private: &Private, primary: &str) -> bool {
        let engaged =
            private.engaged.as_ref().is_some_and(|(engaged, at)| engaged == primary && at.elapsed() < ENGAGED_FOR);
        state.selected_chat.as_deref() == Some(primary) && engaged
    }

    /// The dot for a message that is new and unread, and older than the newest one of its chat.
    /// Returns the chat as `show_newest` does.
    fn show_late(&self, state: &mut AppState, events: &mut Vec<StoreEvent>, message: &Message) -> Option<String> {
        if message.from_me || message.date_read.is_some() {
            return None;
        }
        let in_view = {
            let mut private = self.private.lock();
            let in_view = self.in_view(state, &private, conversation_guid(&state.grouping, &message.chat_guid));
            note_read(&mut private, message, in_view);
            in_view
        };
        self.patch_chat(state, events, &message.chat_guid, |row| row.unread = !in_view);
        in_view.then(|| message.chat_guid.clone())
    }

    /// Puts the newest message of a chat on its row in the list. Returns the chat when it is
    /// in view, so the server has to hear that this was read.
    fn show_newest(
        &self,
        state: &mut AppState,
        events: &mut Vec<StoreEvent>,
        message: &Message,
        is_new: bool,
        arrival: Arrival,
    ) -> Option<String> {
        let chat_guid = &message.chat_guid;
        let primary = conversation_guid(&state.grouping, chat_guid);
        let (read, marked_unread, selected_and_visible) = {
            let mut private = self.private.lock();
            // One the socket brings now was not here to be read, however late it is.
            let read_here = (!arrival.told() || !is_new) && read_here(&private, message);
            let in_view = self.in_view(state, &private, primary);
            if arrival.streamed() && is_new && !message.from_me && message.date_read.is_none() {
                note_read(&mut private, message, in_view);
            }
            (message.date_read.is_some() || read_here, private.forced_unread.contains(chat_guid), in_view)
        };
        self.patch_chat(state, events, chat_guid, |row| {
            row.last_message = Some(message.clone());
            row.last_activity = row.last_activity.max(message.date);
            if selected_and_visible {
                row.unread = false;
            } else if !message.from_me && (is_new || read) {
                // Read on another device, it takes the dot away without waiting for the sweep.
                row.unread = !read || marked_unread;
            }
        });
        // The chat is already flagged read by now, so `mark_read` would skip it; tell the server directly.
        (is_new && !message.from_me && selected_and_visible && arrival != Arrival::Local).then(|| chat_guid.clone())
    }

    fn apply_message(
        &self,
        state: &mut AppState,
        events: &mut Vec<StoreEvent>,
        incoming: Message,
        arrival: Arrival,
    ) -> Followup {
        let mut followup = Followup::default();
        let incoming = self.named_message(incoming);
        if incoming.reaction.is_some() {
            self.stash_reaction(state, events, &incoming, arrival);
            return followup;
        }
        let chat_guid = incoming.chat_guid.clone();
        let list = state.messages.entry(chat_guid.clone()).or_default();
        // One message is one send: the one that has it keeps it.
        let taken = |row: &Arc<Message>| {
            row.guid == incoming.guid && row.temp_guid.is_some() && row.temp_guid != incoming.temp_guid
        };
        let misnamed = incoming.temp_guid.as_ref().filter(|temp| **temp != incoming.guid).is_some_and(|temp| {
            let never_left = |item: &OutboxItem| item.temp_guid == *temp && !item.confirmable();
            list.iter().any(taken) || self.private.lock().outbox.iter().any(never_left)
        });
        let incoming = if misnamed { Message { temp_guid: None, ..incoming } } else { incoming };
        let existing_index = match incoming.temp_guid.as_ref().filter(|temp| **temp != incoming.guid) {
            Some(temp) => {
                let mine = |item: &Message| &item.guid == temp || item.temp_guid.as_ref() == Some(temp);
                // Named twice, as two messages: the last one stands.
                if let Some(other) =
                    list.iter_mut().find(|item| mine(item) && item.guid != *temp && item.guid != incoming.guid)
                {
                    *other = Arc::new(Message { temp_guid: None, ..(**other).clone() });
                }
                // The echo without our name on it came first and has a row of its own.
                if list.iter().any(|item| item.guid == incoming.guid) {
                    let before = list.len();
                    list.retain(|item| item.guid != *temp);
                    if list.len() != before {
                        push_event(events, StoreEvent::Thread(chat_guid.clone()));
                    }
                }
                let position = list.iter().position(|item| item.guid == incoming.guid || mine(item));
                if let Some(row) = position.map(|at| &mut list[at])
                    && row
                        .attachments
                        .iter()
                        .any(|file| file.local_path.as_ref().is_some_and(|path| self.is_copy(path)))
                {
                    let files = Arc::make_mut(row).attachments.iter_mut();
                    files.for_each(|file| file.local_path = file.local_path.take().filter(|path| !self.is_copy(path)));
                }
                let mut private = self.private.lock();
                if let Some(at) = private.outbox.iter().position(|item| item.temp_guid == *temp) {
                    self.outbox_changed.notify_one();
                    let sent = private.outbox.remove(at);
                    drop(private);
                    self.save_soon();
                    sent.iter().for_each(|item| self.let_go(&item.send));
                    let sent = sent.filter(|item| item.chat_guid != chat_guid);
                    // Sent as SMS it is in another chat than the one it was typed in.
                    if let Some(sent) = sent {
                        if let Some(list) = state.messages.get_mut(&sent.chat_guid) {
                            list.retain(|item| item.guid != *temp);
                        }
                        push_event(events, StoreEvent::Thread(sent.chat_guid));
                    }
                }
                position
            }
            None => list.iter().position(|item| item.guid == incoming.guid),
        };
        let is_new = existing_index.is_none();
        let list = state.messages.entry(chat_guid.clone()).or_default();
        let message = match existing_index {
            Some(index) => {
                let existing = list[index].clone();
                // The server leaves the receipt fields out of some copies (a notification's
                // message has no quiet-delivery flags), and a read never un-reads.
                let merged = Message {
                    date_read: incoming.date_read.or(existing.date_read),
                    date_delivered: incoming.date_delivered.or(existing.date_delivered),
                    delivered_quietly: incoming.delivered_quietly.or(existing.delivered_quietly),
                    notified: incoming.notified.or(existing.notified),
                    attachments: merge_attachments(&existing.attachments, &incoming.attachments),
                    tapbacks: match self.transport.table() {
                        None => settle_tapbacks(&existing.tapbacks, &incoming.tapbacks),
                        Some(_) if incoming.tapbacks.is_empty() => existing.tapbacks.clone(),
                        Some(_) => incoming.tapbacks.clone(),
                    },
                    temp_guid: existing.temp_guid.clone().or_else(|| incoming.temp_guid.clone()),
                    ..incoming
                };
                // A re-read that brings back what is already here must not touch state at all.
                if *existing == merged {
                    if is_news(&self.private.lock(), &existing, arrival, false, false) {
                        self.announce(state, events, existing, None, arrival);
                    }
                    return followup;
                }
                let message = Arc::new(merged);
                list.remove(index);
                let position = insert_sorted(list, message.clone());
                if position == index && existing.guid == message.guid {
                    push_event(
                        events,
                        StoreEvent::Message { chat_guid: chat_guid.clone(), message_guid: message.guid.clone() },
                    );
                } else {
                    push_event(events, StoreEvent::Thread(chat_guid.clone()));
                }
                message
            }
            None => {
                let pending = self.private.lock().pending_reactions.remove(&incoming.guid);
                let mut incoming = incoming;
                for entry in pending.unwrap_or_default() {
                    let tapback = Tapback {
                        guid: entry.guid,
                        kind: entry.kind,
                        emoji: entry.emoji,
                        from_me: entry.from_me,
                        sender: entry.sender,
                        part: entry.part,
                    };
                    incoming.tapbacks = merge_tapback(&incoming.tapbacks, tapback, entry.removed);
                }
                let message = Arc::new(incoming);
                insert_sorted(list, message.clone());
                push_event(events, StoreEvent::Thread(chat_guid.clone()));
                message
            }
        };
        // A page of old rows says nothing about a chat marked unread here.
        if is_new && (arrival == Arrival::Local || arrival.told()) {
            self.private.lock().forced_unread.remove(&chat_guid);
        }
        let newest_is_this = state
            .messages
            .get(&chat_guid)
            .and_then(|list| list.last())
            .is_some_and(|newest| newest.guid == message.guid)
            && state
                .chat(&chat_guid)
                .and_then(|chat| chat.last_message.as_ref())
                .is_none_or(|last| last.date <= message.date);
        let news = is_news(&self.private.lock(), &message, arrival, is_new, newest_is_this);
        match state.chat(&chat_guid).cloned() {
            Some(_) if newest_is_this => {
                followup.read_receipt = self.show_newest(state, events, &message, is_new, arrival)
            }
            Some(_) if is_new && arrival.streamed() => followup.read_receipt = self.show_late(state, events, &message),
            None if arrival != Arrival::Local => followup.fetch_chat = Some(chat_guid.clone()),
            _ => {}
        }
        if news {
            self.announce(state, events, message.clone(), None, arrival);
        }
        if is_new && !message.from_me {
            for member in conversation_members(&state.grouping, &chat_guid) {
                self.show_typing(state, events, &member, false);
            }
        }
        followup
    }
}

#[cfg(feature = "testing")]
impl MessagesStore {
    /// As after a start, for a server that answers requests and has no socket: with what is on
    /// disk, the server known, `chats` listed and the first of them open.
    pub async fn start_without_socket(&self, chats: &[&str]) {
        self.restore().await;
        self.inner.state.write().cursor.get_or_insert(RowCursor { row: 1, guid: Some("first".into()) });
        self.handle(TransportEvent::Server(self.transport().server_info().await.unwrap()));
        self.handle(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
        for (guid, date) in chats.iter().zip(1..) {
            let row = Chat { guid: guid.to_string(), identifier: guid.to_string(), is_group: true, ..Chat::default() };
            self.handle(TransportEvent::Chat(Chat { last_activity: date, ..row }));
        }
        self.select_chat(chats.first().copied()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conversations::conversation_focus;
    use crate::gifs::favorite_gifs;
    use crate::model::Reaction;
    use crate::transport::{MAC_OTHER, MAC_SILENT, MAC_UNKNOWN, MessageTable, Page, SearchFilters, StoredMessage};
    use async_trait::async_trait;
    use futures_util::StreamExt;
    use std::sync::atomic::AtomicU64;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn info() -> ServerInfo {
        ServerInfo {
            version: "test".into(),
            macos_version: Some("15.0".into()),
            icloud_account: Some("me".into()),
            ..ServerInfo::default()
        }
    }

    fn private_api() -> ServerInfo {
        ServerInfo { private_api: true, helper_connected: true, ..info() }
    }

    fn handle(address: &str) -> Handle {
        Handle { address: address.into(), service: Service::IMessage, name: None, avatar: None }
    }

    fn chat(guid: &str, last_activity: Millis) -> Chat {
        Chat {
            guid: guid.into(),
            identifier: guid.into(),
            participants: vec![handle(guid)],
            last_activity,
            ..Chat::default()
        }
    }

    fn message(chat_guid: &str, text: &str, date: Millis, from_me: bool) -> Message {
        let n = SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        Message {
            guid: format!("msg-{n}"),
            chat_guid: chat_guid.into(),
            text: text.into(),
            from_me,
            date,
            ..Message::default()
        }
    }

    fn media(chat_guid: &str, attachment_guid: &str, date: Millis, bytes: u64, mime: &str) -> Message {
        Message {
            attachments: vec![Attachment {
                guid: attachment_guid.into(),
                name: format!("file-{attachment_guid}"),
                mime: mime.into(),
                bytes,
                width: None,
                height: None,
                measured: false,
                is_sticker: false,
                local_path: None,
                hidden: false,
                duration_ms: None,
            }],
            ..message(chat_guid, "", date, false)
        }
    }

    fn gif(id: &str) -> Gif {
        Gif {
            id: id.into(),
            preview_url: format!("https://static.klipy.com/{id}/sm.gif"),
            gif_url: format!("https://static.klipy.com/{id}/hd.gif"),
            width: 200,
            height: 200,
        }
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Failure {
        Network,
        /// Nothing takes the connection.
        Refused,
        /// The message goes out and the answer does not come back.
        LostReply,
        /// The server is at it already.
        Queued,
        Server,
    }

    struct Fake {
        listeners: Vec<mpsc::UnboundedSender<TransportEvent>>,
        connect_attempts: u32,
        fail_connects: u32,
        chats: Vec<Chat>,
        messages: Vec<Message>,
        attachment_source: Option<String>,
        send_calls: Vec<String>,
        /// The `reply_to` of each text send, in order.
        reply_calls: Vec<Option<String>>,
        send_failures: VecDeque<Failure>,
        /// The temp guid the next answer to a send carries.
        answer_names: Option<String>,
        /// The message the next answer is, instead of a new one.
        answer_guid: Option<String>,
        send_delay_ms: u64,
        list_failure: Option<TransportError>,
        /// The rows each `load_rows` asked for.
        row_calls: Vec<i64>,
        guid_calls: Vec<Vec<String>>,
        change_calls: usize,
        /// Makes the server refuse every batch that asks for this one.
        poison: Option<String>,
        /// How many of the next batches get no answer.
        guids_dropped: usize,
        /// Chats whose messages the server refuses to list.
        missing_chats: Vec<String>,
        load_calls: Vec<String>,
        attachment_calls: Vec<String>,
        prepare_calls: Vec<PathBuf>,
        uploads: Vec<Vec<u8>>,
        /// Files whose disk never answers.
        hanging_files: Vec<PathBuf>,
        /// The text each new conversation was asked for with.
        start_calls: Vec<String>,
        start_failures: VecDeque<Failure>,
        start_delay_ms: u64,
        mark_read_calls: Vec<String>,
        delete_failure: Option<TransportError>,
        delete_calls: Vec<String>,
        rename_failure: Option<TransportError>,
        cancel_failure: Option<TransportError>,
        /// Holds a delete, a rename or the chat list open, so a test can look at the state in between.
        action_delay_ms: u64,
        /// Holds every page of the chat list but the first back, once it was made up, and makes pages this small.
        chat_page_delay_ms: u64,
        chat_page: usize,
        /// Holds an answer that lists messages back, once it was made up.
        page_delay_ms: u64,
        /// Holds the count of new rows back.
        rows_delay_ms: u64,
        focus_calls: Vec<String>,
        focus: FocusStatus,
        notify_calls: Vec<String>,
        notify_failure: Option<TransportError>,
        react_calls: Vec<(TapbackKind, ReactOptions)>,
        react_failure: Option<TransportError>,
        scheduled: Vec<ScheduledMessage>,
        scheduled_seq: u32,
        server_info: ServerInfo,
        info_calls: usize,
        info_failure: Option<TransportError>,
        /// Holds what the server says about itself back.
        info_delay_ms: u64,
        /// Another Mac answers at the address, with other messages at the same rows.
        elsewhere: bool,
        /// The connection is gone again before `connect` returns.
        drops_at_once: bool,
        /// What the address book reads as from the next refresh on.
        next_contacts: Option<Vec<Contact>>,
        contacts_delay_ms: u64,
    }

    impl Fake {
        /// A message's row is its place in `messages`, counted from 1. What is at 0 has left the chats.
        fn guid_at(&self, row: i64) -> Option<String> {
            let guid = if row == 0 {
                Some("first")
            } else {
                self.messages.get(row as usize - 1).map(|item| item.guid.as_str())
            };
            guid.map(|guid| if self.elsewhere { format!("{guid} elsewhere") } else { guid.to_owned() })
        }

        fn chat_page(&self, page: usize) -> TransportResult<(Page<Chat>, u64)> {
            if let Some(error) = self.list_failure.clone() {
                return Err(error);
            }
            let items = self
                .chats
                .iter()
                .skip(page.saturating_mul(self.chat_page))
                .take(self.chat_page)
                .map(|chat| {
                    let newest = self
                        .messages
                        .iter()
                        .filter(|item| item.chat_guid == chat.guid)
                        .max_by_key(|item| item.date)
                        .cloned();
                    Chat { last_message: newest.or_else(|| chat.last_message.clone()), ..chat.clone() }
                })
                .collect();
            let has_more = self.chats.len() > (page + 1).saturating_mul(self.chat_page);
            Ok((Page { items, has_more }, if page > 0 { self.chat_page_delay_ms } else { 0 }))
        }
    }

    /// Every failure the network can produce and every answer the server can give, on demand.
    struct FakeTransport(Mutex<Fake>);

    impl FakeTransport {
        fn new(chats: Vec<Chat>) -> Arc<Self> {
            Arc::new(Self(Mutex::new(Fake {
                listeners: Vec::new(),
                connect_attempts: 0,
                fail_connects: 0,
                chats,
                messages: Vec::new(),
                attachment_source: None,
                send_calls: Vec::new(),
                reply_calls: Vec::new(),
                send_failures: VecDeque::new(),
                answer_names: None,
                answer_guid: None,
                send_delay_ms: 0,
                list_failure: None,
                row_calls: Vec::new(),
                guid_calls: Vec::new(),
                poison: None,
                guids_dropped: 0,
                change_calls: 0,
                missing_chats: Vec::new(),
                load_calls: Vec::new(),
                attachment_calls: Vec::new(),
                prepare_calls: Vec::new(),
                uploads: Vec::new(),
                hanging_files: Vec::new(),
                start_calls: Vec::new(),
                start_failures: VecDeque::new(),
                start_delay_ms: 0,
                mark_read_calls: Vec::new(),
                delete_failure: None,
                delete_calls: Vec::new(),
                rename_failure: None,
                cancel_failure: None,
                action_delay_ms: 0,
                chat_page_delay_ms: 0,
                chat_page: usize::MAX,
                page_delay_ms: 0,
                rows_delay_ms: 0,
                focus_calls: Vec::new(),
                focus: FocusStatus::None,
                notify_calls: Vec::new(),
                notify_failure: None,
                react_calls: Vec::new(),
                react_failure: None,
                scheduled: Vec::new(),
                scheduled_seq: 0,
                server_info: info(),
                info_calls: 0,
                info_failure: None,
                info_delay_ms: 0,
                elsewhere: false,
                drops_at_once: false,
                next_contacts: None,
                contacts_delay_ms: 0,
            })))
        }

        fn lock(&self) -> parking_lot::MutexGuard<'_, Fake> {
            self.0.lock()
        }

        fn emit(&self, event: TransportEvent) {
            self.lock().listeners.retain(|tx| tx.send(event.clone()).is_ok());
        }

        async fn delay(&self) {
            let ms = self.lock().action_delay_ms;
            if ms > 0 {
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
        }
    }

    fn unsupported<T>() -> TransportResult<T> {
        Err(TransportError::Network("not in this test".into()))
    }

    #[async_trait]
    impl MessageTable for FakeTransport {
        async fn latest_row(&self) -> TransportResult<RowCursor> {
            let row = self.lock().messages.len() as i64;
            Ok(RowCursor { row, guid: self.lock().guid_at(row) })
        }

        async fn guid_at(&self, row: i64) -> TransportResult<Option<String>> {
            Ok(self.lock().guid_at(row))
        }

        async fn rows_since(&self, cursor: &RowCursor) -> TransportResult<Option<u64>> {
            let delay = self.lock().rows_delay_ms;
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let fake = self.lock();
            let same_table = cursor.guid.is_none() || fake.guid_at(cursor.row) == cursor.guid;
            Ok(same_table.then(|| fake.messages.len().saturating_sub(cursor.row as usize) as u64))
        }

        async fn load_rows(&self, after: i64, through: i64) -> TransportResult<Vec<StoredMessage>> {
            let mut fake = self.lock();
            fake.row_calls.push(through - after);
            let rows = fake
                .messages
                .iter()
                .enumerate()
                .map(|(index, item)| StoredMessage { row: index as i64 + 1, message: item.clone() });
            Ok(rows.filter(|stored| stored.row > after && stored.row <= through).collect())
        }

        async fn changed_messages(
            &self,
            since: Millis,
            until: Option<Millis>,
            limit: u32,
            offset: u32,
        ) -> TransportResult<Page<Message>> {
            let mut fake = self.lock();
            fake.change_calls += 1;
            let changed: Vec<Message> = fake
                .messages
                .iter()
                .filter(|item| {
                    [item.date_read, item.date_delivered, item.date_edited]
                        .iter()
                        .flatten()
                        .any(|at| *at > since && until.is_none_or(|until| *at <= until))
                })
                .cloned()
                .collect();
            let items: Vec<Message> = changed.iter().skip(offset as usize).take(limit as usize).cloned().collect();
            Ok(Page { has_more: offset as usize + items.len() < changed.len(), items })
        }
    }

    #[async_trait]
    impl Transport for FakeTransport {
        fn table(&self) -> Option<&dyn MessageTable> {
            Some(self)
        }

        fn kind(&self) -> TransportKind {
            TransportKind::BlueBubbles
        }

        async fn connect(&self) -> TransportResult<ServerInfo> {
            let (fail, info) = {
                let mut fake = self.lock();
                fake.connect_attempts += 1;
                let fail = fake.fail_connects > 0;
                if fail {
                    fake.fail_connects -= 1;
                }
                (fail, fake.server_info.clone())
            };
            if fail {
                self.emit(TransportEvent::Connection {
                    status: ConnectionStatus::Offline,
                    error: Some("fetch failed".into()),
                });
                return Err(TransportError::Network("fetch failed".into()));
            }
            self.emit(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
            if self.lock().drops_at_once {
                self.emit(TransportEvent::Connection {
                    status: ConnectionStatus::Offline,
                    error: Some("transport close".into()),
                });
            }
            Ok(info)
        }

        async fn disconnect(&self) {}

        async fn server_info(&self) -> TransportResult<ServerInfo> {
            let delay = {
                let mut fake = self.lock();
                fake.info_calls += 1;
                fake.info_delay_ms
            };
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let fake = self.lock();
            fake.info_failure.clone().map_or(Ok(fake.server_info.clone()), Err)
        }

        fn subscribe(&self) -> mpsc::UnboundedReceiver<TransportEvent> {
            let (tx, rx) = mpsc::unbounded_channel();
            self.lock().listeners.push(tx);
            rx
        }

        fn seed_contacts(&self, _contacts: &[Contact]) {}

        async fn refresh_contacts(&self) -> TransportResult<()> {
            let delay = self.lock().contacts_delay_ms;
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            let next = self.lock().next_contacts.take();
            if let Some(contacts) = next {
                self.emit(TransportEvent::Contacts(contacts));
            }
            Ok(())
        }

        /// Like the real server, every row carries its newest message.
        async fn list_chats(&self, options: ListChatsOptions) -> TransportResult<Page<Chat>> {
            self.delay().await;
            let page = (options.offset.unwrap_or(0) / CHAT_PAGE) as usize;
            let (page, delay) = self.lock().chat_page(page)?;
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Ok(page)
        }
        async fn get_chat(&self, chat_guid: &str) -> TransportResult<Chat> {
            self.lock()
                .chats
                .iter()
                .find(|chat| chat.guid == chat_guid)
                .cloned()
                .ok_or(TransportError::Server { status: 404, message: "no chat".into() })
        }

        async fn load_messages(&self, chat_guid: &str, options: LoadMessagesOptions) -> TransportResult<Page<Message>> {
            let (mut all, delay): (Vec<Message>, u64) = {
                let mut fake = self.lock();
                fake.load_calls.push(chat_guid.into());
                if fake.missing_chats.iter().any(|missing| missing == chat_guid) {
                    return Err(TransportError::Server { status: 404, message: "Chat does not exist!".into() });
                }
                let listed = fake.messages.iter().filter(|item| {
                    item.chat_guid == chat_guid && options.before.is_none_or(|before| item.date <= before)
                });
                (listed.cloned().collect(), fake.page_delay_ms)
            };
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            all.sort_by_key(|item| item.date);
            let end = all.len().saturating_sub(options.offset as usize);
            let start = end.saturating_sub(options.limit as usize);
            Ok(Page { has_more: start > 0, items: all[start..end].to_vec() })
        }

        async fn messages_by_guid(&self, guids: &[String]) -> TransportResult<Vec<Message>> {
            let mut fake = self.lock();
            fake.guid_calls.push(guids.to_vec());
            if fake.guids_dropped > 0 {
                fake.guids_dropped -= 1;
                return Err(TransportError::Network("connection reset".into()));
            }
            if fake.poison.as_ref().is_some_and(|poison| guids.contains(poison)) {
                return Err(TransportError::Server { status: 500, message: "Server Error".into() });
            }
            Ok(fake.messages.iter().filter(|item| guids.contains(&item.guid)).cloned().collect())
        }

        async fn search_messages(&self, _query: &str, _filters: &SearchFilters) -> TransportResult<Vec<Message>> {
            unsupported()
        }

        async fn list_contacts(&self) -> TransportResult<Vec<Contact>> {
            Ok(Vec::new())
        }

        async fn send_text(
            &self,
            _: Cleared,
            chat_guid: &str,
            text: &str,
            options: SendTextOptions,
        ) -> TransportResult<Message> {
            let (sent, delay) = {
                let mut fake = self.lock();
                fake.send_calls.push(text.into());
                fake.reply_calls.push(options.reply_to);
                match fake.send_failures.pop_front() {
                    Some(Failure::Network) => return Err(TransportError::Network("fetch failed".into())),
                    Some(Failure::Refused) => return Err(TransportError::Unsent("connection refused".into())),
                    Some(Failure::LostReply) => {
                        fake.messages.push(message(chat_guid, text, now_ms(), true));
                        return Err(TransportError::Network("connection reset".into()));
                    }
                    Some(Failure::Queued) => return Err(TransportError::Queued("already queued".into())),
                    Some(Failure::Server) => {
                        return Err(TransportError::Server { status: 400, message: "the server said no".into() });
                    }
                    None => {}
                }
                let sent = message(chat_guid, text, now_ms(), true);
                fake.messages.push(sent.clone());
                let guid = fake.answer_guid.take().unwrap_or(sent.guid);
                (Message { guid, ..sent }, fake.send_delay_ms)
            };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            Ok(Message { temp_guid: self.lock().answer_names.take(), ..sent })
        }

        async fn prepare_attachment(&self, path: &Path) -> TransportResult<Upload> {
            let hangs = {
                let mut fake = self.lock();
                fake.prepare_calls.push(path.to_owned());
                fake.hanging_files.iter().any(|hanging| hanging == path)
            };
            if hangs {
                std::future::pending::<()>().await;
            }
            Upload::read(path).await.map_err(|error| TransportError::Unsent(error.to_string()))
        }

        async fn send_attachment(
            &self,
            cleared: Cleared,
            chat_guid: &str,
            upload: Upload,
            options: SendAttachmentOptions,
        ) -> TransportResult<Message> {
            self.lock().uploads.push(upload.bytes.clone());
            self.send_text(
                cleared,
                chat_guid,
                &upload.path.to_string_lossy(),
                SendTextOptions { temp_guid: options.temp_guid, ..SendTextOptions::default() },
            )
            .await
        }

        async fn attachment_path(
            &self,
            attachment_guid: &str,
            _options: AttachmentPathOptions,
            progress: OnProgress,
        ) -> TransportResult<PathBuf> {
            progress(Some(DownloadProgress { received: 250, total: None }));
            self.delay().await;
            progress(None);
            let mut fake = self.lock();
            fake.attachment_calls.push(attachment_guid.into());
            Ok(PathBuf::from(fake.attachment_source.clone().unwrap_or_else(|| format!("/cache/{attachment_guid}.jpg"))))
        }

        async fn create_chat(
            &self,
            _: Cleared,
            addresses: &[String],
            first_message: &str,
            _service: Option<Service>,
        ) -> TransportResult<Chat> {
            let (failure, delay) = {
                let mut fake = self.lock();
                fake.start_calls.push(first_message.to_owned());
                (fake.start_failures.pop_front(), fake.start_delay_ms)
            };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            match failure {
                Some(Failure::Server) => {
                    Err(TransportError::Server { status: 400, message: "the server said no".into() })
                }
                Some(_) => Err(TransportError::Network("connection reset".into())),
                None => Ok(chat(&addresses[0], now_ms())),
            }
        }

        async fn mark_read(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
            self.lock().mark_read_calls.push(chat_guid.into());
            Ok(())
        }

        async fn delete_chat(&self, _: Cleared, chat_guid: &str) -> TransportResult<()> {
            self.lock().delete_calls.push(chat_guid.to_owned());
            self.delay().await;
            let mut fake = self.lock();
            if let Some(failure) = fake.delete_failure.clone() {
                return Err(failure);
            }
            fake.chats.retain(|chat| chat.guid != chat_guid);
            Ok(())
        }

        async fn schedule_text(
            &self,
            _: Cleared,
            chat_guid: &str,
            text: &str,
            send_at: Millis,
        ) -> TransportResult<ScheduledMessage> {
            let mut fake = self.lock();
            fake.scheduled_seq += 1;
            let message = ScheduledMessage {
                id: format!("sched-{}", fake.scheduled_seq),
                chat_guid: chat_guid.into(),
                text: text.into(),
                send_at,
            };
            fake.scheduled.push(message.clone());
            Ok(message)
        }

        async fn list_scheduled(&self) -> TransportResult<Vec<ScheduledMessage>> {
            Ok(self.lock().scheduled.clone())
        }

        async fn cancel_scheduled(&self, _: Cleared, id: &str) -> TransportResult<()> {
            let mut fake = self.lock();
            if let Some(error) = fake.cancel_failure.clone() {
                return Err(error);
            }
            fake.scheduled.retain(|item| item.id != id);
            Ok(())
        }

        async fn react(
            &self,
            _: Cleared,
            _chat_guid: &str,
            _message_guid: &str,
            kind: TapbackKind,
            options: ReactOptions,
        ) -> TransportResult<()> {
            self.lock().react_calls.push((kind, options));
            self.delay().await;
            self.lock().react_failure.clone().map_or(Ok(()), Err)
        }

        async fn set_typing(&self, _chat_guid: &str, _typing: bool) -> TransportResult<()> {
            Ok(())
        }

        async fn mark_unread(&self, _: Cleared, _chat_guid: &str) -> TransportResult<()> {
            Ok(())
        }

        async fn edit_message(
            &self,
            _: Cleared,
            _chat_guid: &str,
            _message_guid: &str,
            _text: &str,
            _options: EditOptions,
        ) -> TransportResult<Message> {
            unsupported()
        }

        async fn unsend_message(
            &self,
            _: Cleared,
            _chat_guid: &str,
            _message_guid: &str,
            _part_index: Option<u32>,
        ) -> TransportResult<()> {
            Ok(())
        }

        async fn rename_group(&self, _: Cleared, _chat_guid: &str, _name: &str) -> TransportResult<()> {
            self.delay().await;
            self.lock().rename_failure.clone().map_or(Ok(()), Err)
        }

        async fn add_participant(&self, _: Cleared, _chat_guid: &str, _address: &str) -> TransportResult<()> {
            Ok(())
        }

        async fn remove_participant(&self, _: Cleared, _chat_guid: &str, _address: &str) -> TransportResult<()> {
            Ok(())
        }

        async fn leave_group(&self, _: Cleared, _chat_guid: &str) -> TransportResult<()> {
            Ok(())
        }

        async fn set_group_icon(&self, _: Cleared, _chat_guid: &str, _path: &Path) -> TransportResult<()> {
            Ok(())
        }

        async fn focus_status(&self, address: &str) -> TransportResult<FocusStatus> {
            let mut fake = self.lock();
            fake.focus_calls.push(address.into());
            Ok(fake.focus)
        }

        async fn notify_silenced(&self, _: Cleared, _chat_guid: &str, message_guid: &str) -> TransportResult<()> {
            let mut fake = self.lock();
            fake.notify_calls.push(message_guid.into());
            fake.notify_failure.clone().map_or(Ok(()), Err)
        }

        async fn create_facetime_link(&self, _: Cleared) -> TransportResult<String> {
            unsupported()
        }

        async fn answer_facetime(&self, _: Cleared, _call_uuid: &str) -> TransportResult<String> {
            unsupported()
        }

        async fn leave_facetime(&self, _: Cleared, _call_uuid: &str) -> TransportResult<()> {
            Ok(())
        }
    }

    fn options() -> StoreOptions {
        StoreOptions { reconcile_every_ms: Some(0), ..StoreOptions::default() }
    }

    fn store_with(transport: &Arc<FakeTransport>, options: StoreOptions) -> MessagesStore {
        MessagesStore::new(transport.clone(), options, tokio::runtime::Handle::current())
    }

    async fn started(transport: &Arc<FakeTransport>, options: StoreOptions) -> MessagesStore {
        let store = store_with(transport, options);
        store.start().await;
        store
    }

    /// Lets every spawned task and queued transport event run to its next timer.
    async fn settle(store: &MessagesStore) {
        for _ in 0..3 {
            store.sync_events().await;
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
        }
    }

    fn drain(events: &mut broadcast::Receiver<StoreEvent>) -> Vec<StoreEvent> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            out.push(event);
        }
        out
    }

    fn texts(store: &MessagesStore, chat_guid: &str) -> Vec<String> {
        store
            .state()
            .messages
            .get(chat_guid)
            .map(|list| list.iter().map(|item| item.text.clone()).collect())
            .unwrap_or_default()
    }

    fn unread(store: &MessagesStore, chat_guid: &str) -> bool {
        store.state().chat(chat_guid).is_some_and(|chat| chat.unread)
    }

    async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Waits in real time for what the blocking pool or a socket has to do, whatever the clock says.
    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
            tokio::task::yield_now().await;
        }
    }

    fn to_b(text: &str, files: &[PathBuf]) -> NewMessage {
        let recipients = vec![crate::Recipient { address: "b".into(), name: Some("Bee".into()) }];
        NewMessage { recipients, text: text.into(), files: files.to_vec(), asked: false }
    }

    /// A conversation that starts with a text and files.
    mod starting {
        use super::*;
        use serde_json::Value;

        struct Fixture {
            dir: PathBuf,
            files: [PathBuf; 2],
        }

        impl Fixture {
            fn new() -> Self {
                let dir = crate::testing::temp_dir("starting");
                let files = ["one.txt", "two.txt"].map(|name| dir.join(name));
                files.iter().for_each(|file| std::fs::write(file, b"text").unwrap());
                Self { dir, files }
            }

            async fn launch(&self, transport: &Arc<FakeTransport>) -> MessagesStore {
                let cache = Some(Arc::new(StateCache::new(&self.dir.join("cache"))));
                let store = started(transport, StoreOptions { cache, warm_chats: Some(0), ..options() }).await;
                settle(&store).await;
                store
            }

            fn message(&self) -> NewMessage {
                to_b("hello", &self.files)
            }

            fn start(&self, store: &MessagesStore) -> tokio::task::JoinHandle<Result<(), NotStarted>> {
                tokio::spawn(store.create_chat(self.message()))
            }

            fn on_disk(&self) -> Vec<Value> {
                let state = std::fs::read(self.dir.join("cache/state.json")).unwrap();
                let mut state: Value = serde_json::from_slice(&state).unwrap();
                state["outbox"].as_array_mut().map(std::mem::take).unwrap_or_default()
            }

            /// What is beside the state: the draft and the copies.
            fn kept(&self) -> Vec<PathBuf> {
                fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
                    for entry in std::fs::read_dir(dir).into_iter().flatten() {
                        let path = entry.unwrap().path();
                        if path.is_dir() { walk(&path, found) } else { found.push(path) }
                    }
                }
                let mut found = Vec::new();
                walk(&self.dir.join("cache/new-message"), &mut found);
                found
            }

            /// `message` is what New Message shows, with files that hold what they held on the click.
            fn assert_recovered(&self, message: Option<NewMessage>, asked: bool, case: &str) {
                let message = message.unwrap_or_else(|| panic!("{case}: nothing to recover"));
                assert_eq!((&message.recipients, &*message.text), (&self.message().recipients, "hello"), "{case}");
                assert_eq!(message.asked, asked, "{case}");
                assert_eq!(names(&message.files), ["one.txt", "two.txt"], "{case}");
                assert!(message.files.iter().all(|file| std::fs::read(file).unwrap() == b"text"), "{case}");
                assert!(!message.files.iter().any(|file| self.files.contains(file)), "{case}");
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.dir).ok();
            }
        }

        fn names(files: &[PathBuf]) -> Vec<String> {
            files.iter().map(|file| file.file_name().unwrap().to_string_lossy().into_owned()).collect()
        }

        /// The file after one whose answer never came goes once the time of that one is up.
        async fn wait_out(store: &MessagesStore, transport: &FakeTransport) {
            for _ in 0..2 * SEND_ATTACHMENT_TIMEOUT.as_secs() / 5 {
                if !transport.lock().uploads.is_empty() {
                    return;
                }
                tokio::time::advance(Duration::from_secs(5)).await;
                settle(store).await;
                std::thread::sleep(Duration::from_millis(1));
            }
            panic!("the other file never went");
        }

        /// The conversation and the name of every file that was sent.
        fn sent(transport: &FakeTransport) -> Vec<(String, String)> {
            let row = |row: &Message| (row.chat_guid.clone(), names(&[PathBuf::from(&row.text)]).remove(0));
            transport.lock().messages.iter().map(row).collect()
        }

        #[tokio::test(start_paused = true)]
        async fn the_files_go_to_the_conversation_the_server_answers_with_and_once() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().start_delay_ms = 1000;
            let store = fixture.launch(&transport).await;
            let started = fixture.start(&store);
            until("the text", || !transport.lock().start_calls.is_empty()).await;
            store.select_chat(Some("a")).await;
            assert_eq!(store.pending_sends(), 0);
            assert!(store.state().chat("b").is_none());
            fixture.assert_recovered(store.unsent_message(), true, "before the answer");
            started.await.unwrap().unwrap();
            until("the files", || store.pending_sends() == 0).await;
            assert_eq!(sent(&transport), ["one.txt", "two.txt"].map(|name| ("b".into(), name.into())));
            assert_eq!(transport.lock().start_calls, ["hello"]);
            until("the copies to go", || fixture.kept().is_empty()).await;
            assert!(
                !store.state().messages["b"]
                    .iter()
                    .flat_map(|row| &row.attachments)
                    .any(|file| { file.local_path.as_ref().is_some_and(|path| store.inner.is_copy(path)) })
            );
            store.stop().await;
            assert_eq!(store.unsent_message(), None);
        }

        /// What was written since the click, in place too, was not chosen.
        #[tokio::test(start_paused = true)]
        async fn a_file_that_changes_after_the_click_goes_as_it_was() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().start_delay_ms = 1000;
            let store = fixture.launch(&transport).await;
            let started = fixture.start(&store);
            until("the text", || !transport.lock().start_calls.is_empty()).await;
            std::fs::write(&fixture.files[0], b"other").unwrap();
            std::fs::remove_file(&fixture.files[1]).unwrap();
            started.await.unwrap().unwrap();
            until("the files", || store.pending_sends() == 0).await;
            assert_eq!(transport.lock().uploads, [b"text", b"text"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn nothing_goes_when_a_file_cannot_be_copied() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = fixture.launch(&transport).await;
            let folder = fixture.dir.join("folder");
            std::fs::create_dir(&folder).unwrap();
            for bad in [fixture.dir.join("gone.txt"), folder] {
                let message = to_b("hello", &[fixture.files[0].clone(), bad.clone()]);
                let not = store.create_chat(message.clone()).await.unwrap_err();
                assert_eq!(not.message, message);
                let name = names(&[bad]).remove(0);
                assert!(not.why.starts_with(&format!("Not sent: \"{name}\" could not be read")), "{}", not.why);
            }
            assert!(transport.lock().start_calls.is_empty() && fixture.kept().is_empty());
            assert_eq!((store.pending_sends(), store.unsent_message()), (0, None));
            store.stop().await;
        }

        #[cfg(target_os = "linux")]
        #[tokio::test(start_paused = true)]
        async fn a_name_that_is_not_text_is_sent_and_survives_a_relaunch() {
            use std::os::unix::ffi::OsStrExt;
            let fixture = Fixture::new();
            let odd = fixture.dir.join(std::ffi::OsStr::from_bytes(b"bad-\xff.txt"));
            std::fs::write(&odd, b"odd").unwrap();
            let first = FakeTransport::new(vec![chat("a", 1000)]);
            let store = fixture.launch(&first).await;
            first.lock().send_delay_ms = 3_600_000;
            store.create_chat(to_b("hello", &[fixture.files[0].clone(), odd])).await.unwrap();
            until("the first file", || !first.lock().uploads.is_empty()).await;
            store.stop().await;
            assert_eq!(fixture.on_disk().len(), 2);

            let second = FakeTransport::new(vec![chat("a", 1000), chat("b", 2000)]);
            let store = fixture.launch(&second).await;
            wait_out(&store, &second).await;
            let uploads = second.lock().uploads.clone();
            assert_eq!((uploads, sent(&second)), (vec![b"odd".to_vec()], vec![("b".into(), "bad-_.txt".into())]));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn without_an_answer_no_file_goes_out() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().start_failures = [Failure::Server, Failure::LostReply, Failure::Server].into();
            let store = fixture.launch(&transport).await;
            let refused = fixture.start(&store).await.unwrap().unwrap_err();
            assert!(refused.why.starts_with("Not sent: "), "{}", refused.why);
            fixture.assert_recovered(Some(refused.message.clone()), false, "refused");
            fixture.assert_recovered(store.unsent_message(), false, "refused");
            // The copies are what a next click sends.
            fixture.files.iter().for_each(|file| std::fs::remove_file(file).unwrap());
            let lost = store.create_chat(refused.message).await.unwrap_err();
            assert_eq!(lost.why, SEND_UNCONFIRMED);
            let refused = store.create_chat(lost.message).await.unwrap_err();
            assert!(refused.why.starts_with("Not sent: "), "{}", refused.why);
            fixture.assert_recovered(Some(refused.message), true, "lost, then refused");
            settle(&store).await;
            assert_eq!((store.pending_sends(), store.state().chat("b").is_none()), (0, true));
            store.stop().await;
            assert!(fixture.on_disk().is_empty() && sent(&transport).is_empty());

            transport.lock().chats.push(chat("b", 2000));
            let store = fixture.launch(&transport).await;
            settle(&store).await;
            assert!(sent(&transport).is_empty());
            assert_eq!(transport.lock().start_calls, ["hello", "hello", "hello"]);
            fixture.assert_recovered(store.unsent_message(), true, "the next launch");
            store.stop().await;
        }

        /// While the server is looked at, while it is at the text, and with an answer that comes
        /// while the app quits.
        #[tokio::test(start_paused = true)]
        async fn a_quit_before_the_answer_sends_no_file_then_or_later_and_loses_nothing() {
            const HOUR_MS: u64 = 3_600_000;
            for (looking, delay) in [(true, 1000), (true, HOUR_MS), (false, 1000), (false, HOUR_MS)] {
                let case = format!("{looking} {delay}");
                let fixture = Fixture::new();
                let first = FakeTransport::new(vec![chat("a", 1000)]);
                let store = fixture.launch(&first).await;
                let looks = first.lock().info_calls;
                {
                    let mut fake = first.lock();
                    if looking { fake.info_delay_ms = delay } else { fake.start_delay_ms = delay }
                }
                let started = fixture.start(&store);
                until("the moment to quit", || {
                    let fake = first.lock();
                    if looking { fake.info_calls > looks } else { !fake.start_calls.is_empty() }
                })
                .await;
                store.stop().await;
                if looking {
                    // Nothing was asked, and nothing will be.
                    tokio::time::advance(Duration::from_millis(2 * delay)).await;
                    assert_eq!(started.await.unwrap().unwrap_err().why, "Not sent: Messages is closing");
                    assert!(first.lock().start_calls.is_empty(), "{case}");
                } else if delay == HOUR_MS {
                    started.abort();
                } else {
                    assert_eq!(started.await.unwrap().unwrap_err().why, SEND_UNCONFIRMED);
                }
                assert!(fixture.on_disk().is_empty() && sent(&first).is_empty(), "{case}");

                let second = FakeTransport::new(vec![chat("a", 1000), chat("b", 2000)]);
                let store = fixture.launch(&second).await;
                settle(&store).await;
                assert_eq!(store.pending_sends(), 0);
                assert!(sent(&second).is_empty() && second.lock().start_calls.is_empty());
                fixture.assert_recovered(store.unsent_message(), !looking, &case);
                store.stop().await;
            }
        }

        /// The click, and at once the quit, before anything of it ran.
        #[tokio::test(start_paused = true)]
        async fn a_quit_right_after_the_click_waits_for_the_message_to_be_kept() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = fixture.launch(&transport).await;
            let started = store.create_chat(fixture.message());
            let stopping = tokio::spawn({
                let store = store.clone();
                async move { store.stop().await }
            });
            settle(&store).await;
            assert!(!stopping.is_finished());
            assert_eq!(started.await.unwrap_err().why, "Not sent: Messages is closing");
            stopping.await.unwrap();
            let store = fixture.launch(&transport).await;
            fixture.assert_recovered(store.unsent_message(), false, "the next launch");
            assert!(transport.lock().start_calls.is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn the_files_are_not_for_another_account_that_signs_in_meanwhile() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().start_delay_ms = 1000;
            let store = fixture.launch(&transport).await;
            let started = fixture.start(&store);
            until("the text", || !transport.lock().start_calls.is_empty()).await;
            store.handle(TransportEvent::Server(ServerInfo { icloud_account: Some("you".into()), ..info() }));
            let not = started.await.unwrap().unwrap_err();
            assert_eq!(not.why, SEND_UNCONFIRMED);
            fixture.assert_recovered(Some(not.message), true, "another account");
            settle(&store).await;
            assert_eq!(store.pending_sends(), 0);
            assert!(sent(&transport).is_empty());
            store.stop().await;
        }

        /// The account changes as soon as the first of a hundred files is on screen.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn no_file_of_a_batch_is_for_the_account_that_comes_in_the_middle_of_it() {
            for _ in 0..5 {
                let fixture = Fixture::new();
                let transport = FakeTransport::new(vec![chat("a", 1000)]);
                let store = started(&transport, options()).await;
                let mut events = store.events();
                let (other, fake) = (store.clone(), transport.clone());
                let switch = std::thread::spawn(move || {
                    let deadline = std::time::Instant::now() + Duration::from_secs(20);
                    let first = |event| matches!(event, StoreEvent::Message { chat_guid, .. } | StoreEvent::Thread(chat_guid) if chat_guid == "b");
                    while !events.try_recv().is_ok_and(first) {
                        assert!(std::time::Instant::now() < deadline);
                    }
                    let you = ServerInfo { icloud_account: Some("you".into()), ..info() };
                    let sent = {
                        let mut fake = fake.lock();
                        fake.server_info = you.clone();
                        fake.uploads.len()
                    };
                    other.handle(TransportEvent::Server(you));
                    sent
                });
                let started = store.create_chat(to_b("hello", &vec![fixture.files[0].clone(); 100])).await;
                let before = switch.join().unwrap();
                if let Err(not) = started {
                    // The conversation was listed and the account gone before the files were queued.
                    assert_eq!((&*not.why, not.message.files.len()), (SEND_UNCONFIRMED, 100));
                    assert_eq!((store.pending_sends(), transport.lock().uploads.len()), (0, 0));
                    store.stop().await;
                    continue;
                }
                let marks: Vec<_> =
                    store.inner.private.lock().outbox.iter().map(|item| item.marks.clone().unwrap().account).collect();
                assert!(marks.iter().all(|account| account == "me"));
                wait_for("the sends to end", || store.pending_sends() == 0).await;
                // One can have been cleared to go when the account changed.
                let uploads = transport.lock().uploads.len();
                assert!(uploads <= before + 1, "{uploads} went, {before} of them before");
                let failed = store.state().messages["b"].iter().filter(|row| row.error.is_some()).count();
                assert_eq!(uploads + failed, 100);
                store.stop().await;
            }
        }

        /// The app dies with the files queued and none of that on disk yet.
        #[tokio::test(start_paused = true)]
        async fn a_crash_before_the_queue_is_on_disk_leaves_the_message() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = fixture.launch(&transport).await;
            store.inner.save().await.unwrap();
            let held = store.inner.options.cache.as_ref().unwrap().hold().await;
            fixture.start(&store).await.unwrap().unwrap();
            assert_eq!(store.pending_sends(), 2);
            assert!(fixture.on_disk().is_empty());

            let next = FakeTransport::new(vec![chat("a", 1000), chat("b", 2000)]);
            let after = fixture.launch(&next).await;
            fixture.assert_recovered(after.unsent_message(), true, "after the crash");
            assert_eq!((after.pending_sends(), sent(&next).len(), next.lock().start_calls.len()), (0, 0, 0));
            drop(held);
            after.stop().await;
            store.stop().await;
        }

        /// The app dies between the write of the queue and the removal of the draft.
        #[tokio::test(start_paused = true)]
        async fn a_draft_whose_files_are_queued_is_not_shown_again() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().start_delay_ms = 1000;
            transport.lock().send_delay_ms = 3_600_000;
            let store = fixture.launch(&transport).await;
            let started = fixture.start(&store);
            until("the text", || !transport.lock().start_calls.is_empty()).await;
            let draft = fixture.dir.join("cache/new-message/draft.json");
            let written = std::fs::read(&draft).unwrap();
            started.await.unwrap().unwrap();
            until("the first file", || !transport.lock().uploads.is_empty()).await;
            store.stop().await;
            assert!(!draft.exists());
            std::fs::write(&draft, written).unwrap();

            let next = FakeTransport::new(vec![chat("a", 1000), chat("b", 2000)]);
            let store = fixture.launch(&next).await;
            assert_eq!(store.unsent_message(), None);
            wait_out(&store, &next).await;
            assert_eq!(sent(&next), [("b".to_owned(), "two.txt".to_owned())]);
            assert!(!draft.exists());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_message_that_is_changed_or_discarded_is_so_on_disk() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().start_failures = [Failure::Server].into();
            let store = fixture.launch(&transport).await;
            let NotStarted { message, .. } = fixture.start(&store).await.unwrap().unwrap_err();
            let older = store.keep_new_message(NewMessage { text: "older".into(), ..message.clone() });
            let files = vec![message.files[1].clone()];
            let newer = store.keep_new_message(NewMessage { text: "newer".into(), files, ..message });
            let newer = newer.await.unwrap().unwrap();
            assert_eq!(older.await.unwrap(), None);
            assert_eq!(store.unsent_message(), Some(newer));
            assert_eq!(fixture.kept().len(), 2, "the draft and one copy");
            store.discard_new_message();
            store.stop().await;
            assert!(fixture.kept().is_empty());
            let store = fixture.launch(&transport).await;
            assert_eq!(store.unsent_message(), None);
            store.stop().await;
        }

        /// What an older build sent from a copy, and copies nothing knows of.
        #[tokio::test(start_paused = true)]
        async fn copies_that_nothing_sends_are_removed_at_launch() {
            let fixture = Fixture::new();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = fixture.launch(&transport).await;
            let copy = fixture.dir.join("cache/new-message/old/0/one.txt");
            std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
            std::fs::copy(&fixture.files[0], &copy).unwrap();
            let file = store.attachment_row("a", &copy, None).0.attachments.remove(0);
            store.inner.state.write().reach.insert("a".into(), Reach::Whole);
            store.apply_message(Message { attachments: vec![file], ..message("a", "hi", 1000, true) }, Arrival::Local);
            store.stop().await;
            assert_eq!(fixture.kept().len(), 1);
            let store = fixture.launch(&transport).await;
            assert!(fixture.kept().is_empty());
            assert!(
                store.state().messages["a"]
                    .iter()
                    .flat_map(|row| &row.attachments)
                    .all(|file| file.local_path.is_none())
            );
            store.stop().await;
        }

        /// After the answer they are sends like any other, on disk too.
        #[tokio::test(start_paused = true)]
        async fn a_file_that_is_queued_is_saved_as_one_sent_in_the_conversation() {
            let mut saved = Vec::new();
            for at_once in [true, false] {
                let fixture = Fixture::new();
                let transport = FakeTransport::new(vec![chat("a", 1000)]);
                transport.lock().send_delay_ms = 3_600_000;
                let store = fixture.launch(&transport).await;
                let files = if at_once { &fixture.files[..] } else { &[] };
                store.create_chat(to_b("hello", files)).await.unwrap();
                if !at_once {
                    fixture.files.iter().for_each(|file| store.send_attachment("b", file, None));
                }
                until("the file", || !transport.lock().uploads.is_empty()).await;
                store.stop().await;
                let mut rows = fixture.on_disk();
                assert_eq!(rows.len(), 2);
                for row in &mut rows {
                    let path = PathBuf::from(row["send"]["path"].as_str().unwrap());
                    row["send"]["path"] = names(&[path]).remove(0).into();
                    row["optimistic"]["attachments"][0]["localPath"] = "path".into();
                    row["state"]["deadline"] = 0.into();
                    let own = row["optimistic"]["guid"].as_str().unwrap().to_owned();
                    let date = row["optimistic"]["date"].to_string();
                    *row = serde_json::from_str(&row.to_string().replace(&own, "own").replace(&date, "0")).unwrap();
                }
                saved.push(rows);
            }
            assert_eq!(saved[0], saved[1]);
        }
    }

    mod connecting {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn keeps_retrying_with_backoff_until_the_server_answers() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().fail_connects = 2;
            let store = store_with(&transport, options());
            let running = store.clone();
            let start = tokio::spawn(async move { running.start().await });
            settle(&store).await;
            assert_eq!(store.state().status, ConnectionStatus::Offline);
            assert_eq!(store.state().connection_error.as_deref(), Some("fetch failed"));
            tokio::time::advance(Duration::from_millis(2000)).await;
            settle(&store).await;
            assert_eq!(transport.lock().connect_attempts, 2);
            tokio::time::advance(Duration::from_millis(4000)).await;
            start.await.unwrap();
            assert_eq!(transport.lock().connect_attempts, 3);
            assert_eq!(store.state().status, ConnectionStatus::Online);
            assert_eq!(store.state().connection_error, None);
            assert_eq!(store.state().selected_chat.as_deref(), Some("a"));
            store.stop().await;
        }
    }

    mod sending {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn queues_sends_while_offline_and_flushes_them_in_order_when_the_connection_is_back() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.emit(TransportEvent::Connection {
                status: ConnectionStatus::Offline,
                error: Some("transport close".into()),
            });
            settle(&store).await;
            store.send("a", "first", None);
            store.send("a", "second", None);
            settle(&store).await;
            assert!(transport.lock().send_calls.is_empty());
            assert_eq!(store.pending_sends(), 2);
            assert_eq!(texts(&store, "a"), ["first", "second"]);
            assert!(
                store.state().messages["a"].iter().all(|item| item.temp_guid.as_deref() == Some(item.guid.as_str()))
            );

            transport.emit(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
            settle(&store).await;
            assert_eq!(transport.lock().send_calls, ["first", "second"]);
            assert_eq!(store.pending_sends(), 0);
            assert!(store.state().messages["a"].iter().all(|item| item.guid.starts_with("msg-")));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_queue_that_waits_for_the_connection_takes_the_locks_in_their_order() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.emit(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None });
            settle(&store).await;
            store.send("a", "later", None);
            settle(&store).await;
            // On this task, where the panic of `locks.rs` is seen.
            store.flush_outbox().await;
            assert!(!store.inner.private.lock().flushing);
            assert_eq!(store.pending_sends(), 1);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn sends_queued_offline_survive_a_relaunch() {
            let dir = std::env::temp_dir().join(format!(
                "messages-store-outbox-{}-{}",
                std::process::id(),
                fastrand::u64(..)
            ));
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let cache = Arc::new(StateCache::new(&dir));
            let store =
                started(&transport, StoreOptions { cache: Some(cache.clone()), warm_chats: Some(0), ..options() })
                    .await;
            transport.emit(TransportEvent::Connection {
                status: ConnectionStatus::Offline,
                error: Some("transport close".into()),
            });
            settle(&store).await;
            store.send("a", "while away", None);
            settle(&store).await;
            assert_eq!(store.pending_sends(), 1);
            cache.flush().await;
            store.stop().await;

            let second = FakeTransport::new(vec![chat("a", 1000)]);
            let restarted = started(
                &second,
                StoreOptions { cache: Some(Arc::new(StateCache::new(&dir))), warm_chats: Some(0), ..options() },
            )
            .await;
            until("the send", || restarted.pending_sends() == 0).await;
            assert_eq!(second.lock().send_calls, ["while away"]);
            assert_eq!(restarted.pending_sends(), 0);
            assert!(texts(&restarted, "a").contains(&"while away".to_string()));
            assert!(restarted.state().messages["a"].iter().all(|item| item.guid.starts_with("msg-")));
            restarted.stop().await;
            std::fs::remove_dir_all(&dir).ok();
        }

        #[tokio::test(start_paused = true)]
        async fn a_store_that_takes_over_waits_for_the_last_send_and_the_last_write_of_the_one_before() {
            for answered_in in [STOP_GRACE / 2, STOP_GRACE * 2] {
                let dir = crate::dedupe::tests::TestDir::new("handover");
                let cache = || Some(Arc::new(StateCache::new(&dir.join("cache"))));
                let transport = FakeTransport::new(vec![chat("a", 1000)]);
                let before =
                    started(&transport, StoreOptions { cache: cache(), warm_chats: Some(0), ..options() }).await;
                transport.lock().send_delay_ms = answered_in.as_millis() as u64;
                before.send("a", "first", None);
                until("the first send", || transport.lock().send_calls.len() == 1).await;
                before.send("a", "second", None);

                let second = FakeTransport::new(vec![chat("a", 1000)]);
                second.lock().messages = transport.lock().messages.clone();
                let store = store_with(
                    &second,
                    StoreOptions { cache: cache(), warm_chats: Some(0), after: Some(before.clone()), ..options() },
                );
                // Neither one waits for the other's caller.
                tokio::join!(store.start(), before.stop());
                assert!(
                    before.inner.options.cache.as_ref().unwrap().save(before.inner.snapshot().unwrap()).await.is_err()
                );
                while store.pending_sends() > 0 {
                    tokio::time::advance(Duration::from_secs(5)).await;
                    settle(&store).await;
                }
                assert_eq!(transport.lock().send_calls, ["first"]);
                assert_eq!(second.lock().send_calls, ["second"]);
                let unconfirmed = store.state().messages["a"].iter().filter(|row| row.error.is_some()).count();
                assert_eq!(unconfirmed, usize::from(answered_in > STOP_GRACE));
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_store_replaced_before_it_started_still_ends_the_one_it_was_to_follow() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let first = started(&transport, options()).await;
            let second =
                store_with(&FakeTransport::new(vec![]), StoreOptions { after: Some(first.clone()), ..options() });
            let third = store_with(&transport, StoreOptions { after: Some(second.clone()), ..options() });
            third.start().await;
            assert!(first.stopped() && second.stopped());
            second.start().await;
            assert!(second.inner.private.lock().event_loop.is_none());
            third.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn what_waits_to_be_sent_does_not_depend_on_a_chat_list_in_the_cache() {
            let dir = crate::dedupe::tests::TestDir::new("no-chats");
            let cache = || Some(Arc::new(StateCache::new(&dir.join("cache"))));
            let transport = FakeTransport::new(vec![]);
            let store = started(&transport, StoreOptions { cache: cache(), ..options() }).await;
            transport.emit(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None });
            settle(&store).await;
            store.send("a", "while away", None);
            store.stop().await;

            let restarted = started(&transport, StoreOptions { cache: cache(), ..options() }).await;
            until("the send", || restarted.pending_sends() == 0).await;
            assert_eq!(transport.lock().send_calls, ["while away"]);
            restarted.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_cache_from_before_pending_attachments_has_its_threads_paged_again() {
            let dir = std::env::temp_dir().join(format!(
                "messages-store-pending-{}-{}",
                std::process::id(),
                fastrand::u64(..)
            ));
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport
                .lock()
                .messages
                .extend((0..80).map(|index| message("a", &format!("row {index}"), index + 1, false)));
            let cache = Arc::new(StateCache::new(&dir));
            let store =
                started(&transport, StoreOptions { cache: Some(cache.clone()), warm_chats: Some(0), ..options() })
                    .await;
            store.load_older("a", true).await;
            transport.emit(TransportEvent::Connection {
                status: ConnectionStatus::Offline,
                error: Some("transport close".into()),
            });
            settle(&store).await;
            store.send("a", "while away", None);
            settle(&store).await;
            cache.flush().await;
            store.stop().await;
            let mut old: serde_json::Value =
                serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
            old["version"] = serde_json::json!(1);
            std::fs::write(dir.join("state.json"), old.to_string()).unwrap();

            transport.lock().messages[10].attachment_pending = true;
            let restarted = started(
                &transport,
                StoreOptions { cache: Some(Arc::new(StateCache::new(&dir))), warm_chats: Some(0), ..options() },
            )
            .await;
            until("the send", || restarted.pending_sends() == 0).await;
            assert_eq!(transport.lock().send_calls, ["while away"]);
            restarted.load_older("a", true).await;
            {
                let state = restarted.state();
                assert_eq!(state.messages["a"].len(), 81);
                assert!(state.messages["a"][10].attachment_pending);
            }
            restarted.stop().await;
            std::fs::remove_dir_all(&dir).ok();
        }

        #[tokio::test(start_paused = true)]
        async fn an_echo_without_our_name_on_it_neither_settles_a_send_nor_lets_it_go_twice() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Network]);
            store.send("a", "photo caption", None);
            settle(&store).await;
            let echo = message("a", "photo caption", now_ms(), true);
            transport.emit(TransportEvent::Message(echo.clone()));
            settle(&store).await;
            assert_eq!(texts(&store, "a"), ["photo caption", "photo caption"]);
            transport.lock().messages.push(echo.clone());
            tokio::time::advance(Duration::from_millis(2000)).await;
            settle(&store).await;
            assert_eq!(transport.lock().send_calls, ["photo caption"]);
            assert_eq!(store.pending_sends(), 1);

            // Then the server names it, and the two become one.
            let temp_guid = store.state().messages["a"].iter().find_map(|item| item.temp_guid.clone());
            transport.emit(TransportEvent::Message(Message { temp_guid, ..echo.clone() }));
            settle(&store).await;
            let guids: Vec<String> = store.state().messages["a"].iter().map(|item| item.guid.clone()).collect();
            assert_eq!(guids, [echo.guid]);
            assert_eq!(store.pending_sends(), 0);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn fails_a_send_the_server_refused_and_sends_it_again_when_told_to() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Server]);
            store.send("a", "refused", None);
            settle(&store).await;
            let refused = store.state().messages["a"].iter().find(|item| item.text == "refused").cloned().unwrap();
            assert_eq!(refused.error.as_deref(), Some("the server said no"));
            assert_eq!(store.pending_sends(), 0);

            // Try again drops the failed row and sends the text once more.
            store.retry("a", &refused.guid);
            settle(&store).await;
            assert_eq!(transport.lock().send_calls.last().map(String::as_str), Some("refused"));
            assert!(
                store.state().messages["a"]
                    .iter()
                    .filter(|item| item.text == "refused")
                    .all(|item| item.error.is_none())
            );
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_that_may_have_arrived_is_never_sent_again_from_here() {
            for failure in [Failure::Network, Failure::LostReply, Failure::Queued] {
                let transport = FakeTransport::new(vec![chat("a", 1000)]);
                let store = started(&transport, options()).await;
                transport.lock().send_failures = VecDeque::from([failure]);
                let began = now_ms();
                store.send("a", "ok", None);
                settle(&store).await;
                while store.pending_sends() > 0 {
                    assert!(store.state().messages["a"].iter().all(|row| row.error.is_none()));
                    tokio::time::advance(Duration::from_secs(5)).await;
                    settle(&store).await;
                }
                assert!(now_ms() - began >= SEND_TEXT_TIMEOUT.as_millis() as Millis);
                assert_eq!(transport.lock().send_calls, ["ok"]);
                store.reconcile().await;
                let failed = {
                    let state = store.state();
                    let failed: Vec<&Arc<Message>> =
                        state.messages["a"].iter().filter(|row| row.error.is_some()).collect();
                    assert_eq!(
                        failed.iter().map(|row| row.error.as_deref().unwrap()).collect::<Vec<_>>(),
                        [SEND_UNCONFIRMED]
                    );
                    assert_eq!(state.messages["a"].len(), if failure == Failure::LostReply { 2 } else { 1 });
                    failed[0].guid.clone()
                };
                store.retry("a", &failed);
                settle(&store).await;
                assert_eq!(transport.lock().send_calls, ["ok", "ok"]);
                store.stop().await;
            }
        }

        fn offline(transport: &FakeTransport) {
            transport.emit(TransportEvent::Connection {
                status: ConnectionStatus::Offline,
                error: Some("transport close".into()),
            });
        }

        fn online(transport: &FakeTransport) {
            transport.emit(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
        }

        fn temps(store: &MessagesStore) -> Vec<String> {
            store.inner.private.lock().outbox.iter().map(|item| item.temp_guid.clone()).collect()
        }

        fn errors(store: &MessagesStore, chat_guid: &str) -> Vec<(String, String)> {
            store.state().messages[chat_guid]
                .iter()
                .filter_map(|row| Some((row.text.clone(), row.error.clone()?)))
                .collect()
        }

        /// Lets the time of every send that is not over run out.
        async fn run_out(store: &MessagesStore) {
            for _ in 0..SEND_TEXT_TIMEOUT.as_secs() / 5 + 2 {
                tokio::time::advance(Duration::from_secs(5)).await;
                settle(store).await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn an_answer_that_names_a_send_still_waiting_settles_neither() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            offline(&transport);
            settle(&store).await;
            store.send("a", "first", None);
            store.send("a", "second", None);
            transport.lock().answer_names = Some(temps(&store)[1].clone());
            online(&transport);
            settle(&store).await;
            assert_eq!((transport.lock().send_calls.clone(), store.pending_sends()), (vec!["first".to_owned()], 2));
            assert_eq!(texts(&store, "a"), ["first", "second", "first"]);

            run_out(&store).await;
            assert_eq!(
                (transport.lock().send_calls.clone(), store.pending_sends()),
                (vec!["first".to_owned(), "second".to_owned()], 0)
            );
            assert_eq!(errors(&store, "a"), [("first".to_owned(), SEND_UNCONFIRMED.to_owned())]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn an_answer_that_names_a_send_that_left_settles_that_one() {
            let transport = FakeTransport::new(vec![chat("a", 1000), chat("b", 900)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Network]);
            store.send("a", "first", None);
            settle(&store).await;
            let first = temps(&store)[0].clone();
            transport.lock().answer_names = Some(first.clone());
            store.send("b", "second", None);
            settle(&store).await;
            assert_eq!(transport.lock().send_calls, ["first", "second"]);
            let left = temps(&store);
            assert!(left.len() == 1 && left[0] != first);
            run_out(&store).await;
            assert_eq!((transport.lock().send_calls.len(), errors(&store, "b").len()), (2, 1));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn an_echo_settles_a_send_that_left_and_none_that_did_not() {
            let transport = FakeTransport::new(vec![chat("a", 1000), chat("b", 900)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Server, Failure::Refused]);
            store.send("a", "refused", None);
            store.send("b", "never left", None);
            settle(&store).await;
            offline(&transport);
            settle(&store).await;
            store.send("b", "waiting", None);
            settle(&store).await;
            let named = temps(&store);
            assert_eq!((named.len(), store.pending_sends()), (3, 1));
            for (chat_guid, temp_guid) in ["a", "b", "b"].into_iter().zip(&named) {
                let echo = Message { temp_guid: Some(temp_guid.clone()), ..message(chat_guid, "echo", now_ms(), true) };
                transport.emit(TransportEvent::MessageChanged(echo));
            }
            settle(&store).await;
            assert_eq!(temps(&store), named[1..]);
            assert_eq!(texts(&store, "a"), ["echo"]);
            assert_eq!(texts(&store, "b"), ["never left", "waiting", "echo", "echo"]);
            online(&transport);
            settle(&store).await;
            assert_eq!(
                (transport.lock().send_calls.last().cloned(), store.pending_sends()),
                (Some("waiting".to_owned()), 0)
            );
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_message_answers_to_one_send_only() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Network, Failure::Network]);
            store.send("a", "ok", None);
            store.send("a", "ok", None);
            settle(&store).await;
            run_out(&store).await;
            assert_eq!((transport.lock().send_calls.len(), store.pending_sends()), (2, 1));
            let temps = temps(&store);
            let sent = message("a", "ok", now_ms(), true);
            for temp_guid in &temps {
                transport.emit(TransportEvent::Message(Message { temp_guid: Some(temp_guid.clone()), ..sent.clone() }));
            }
            settle(&store).await;
            let rows: Vec<(String, Option<String>)> =
                store.state().messages["a"].iter().map(|item| (item.guid.clone(), item.temp_guid.clone())).collect();
            assert!(rows.contains(&(sent.guid, Some(temps[0].clone()))), "{rows:?}");
            assert!(rows.contains(&(temps[1].clone(), Some(temps[1].clone()))), "{rows:?}");
            assert_eq!(store.pending_sends(), 1);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_connection_lost_during_the_launch_does_not_keep_the_queue_from_the_next() {
            let dir = crate::dedupe::tests::TestDir::new("dropped");
            let cache = || Some(Arc::new(StateCache::new(&dir.join("cache"))));
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            started(&transport, StoreOptions { cache: cache(), warm_chats: Some(0), ..options() }).await.stop().await;

            transport.lock().drops_at_once = true;
            let store = started(&transport, StoreOptions { cache: cache(), warm_chats: Some(0), ..options() }).await;
            assert_eq!(store.state().status, ConnectionStatus::Offline);
            assert_eq!(store.state().connection_error.as_deref(), Some("transport close"));
            store.send("a", "while away", None);
            settle(&store).await;
            assert!(transport.lock().send_calls.is_empty());
            online(&transport);
            until("the send", || store.pending_sends() == 0).await;
            assert_eq!(transport.lock().send_calls, ["while away"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn every_word_that_the_connection_is_up_wakes_the_queue() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            store.inner.update(|state, events| {
                let temp_guid = next_temp_guid();
                let optimistic = Message {
                    guid: temp_guid.clone(),
                    temp_guid: Some(temp_guid),
                    ..message("a", "left behind", now_ms(), true)
                };
                let send = Outgoing::Text { text: "left behind".into(), reply_to: None, effect: None };
                let marks = store.inner.marks(state);
                store.inner.push_sends(state, events, vec![(optimistic, send)], marks);
            });
            settle(&store).await;
            assert!(transport.lock().send_calls.is_empty());
            online(&transport);
            settle(&store).await;
            assert_eq!(
                (transport.lock().send_calls.clone(), store.pending_sends()),
                (vec!["left behind".to_owned()], 0)
            );
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_runs_out_of_time_without_a_connection_too() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::LostReply]);
            store.send("a", "lost", None);
            settle(&store).await;
            offline(&transport);
            settle(&store).await;
            store.send("a", "after it", None);
            assert_eq!((store.pending_sends(), errors(&store, "a").len()), (2, 0));
            run_out(&store).await;
            assert_eq!(errors(&store, "a"), [("lost".to_owned(), SEND_UNCONFIRMED.to_owned())]);
            assert_eq!(transport.lock().send_calls, ["lost"]);
            online(&transport);
            settle(&store).await;
            assert_eq!(
                (transport.lock().send_calls.clone(), store.pending_sends()),
                (vec!["lost".to_owned(), "after it".to_owned()], 0)
            );
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_clock_that_was_turned_back_does_not_give_a_send_more_time() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Network]);
            store.send("a", "lost", None);
            settle(&store).await;
            store.inner.private.lock().outbox[0].state = SendState::Attempted { deadline: now_ms() + 24 * 3_600_000 };
            run_out(&store).await;
            run_out(&store).await;
            assert_eq!(errors(&store, "a").len(), 1);
            store.stop().await;
        }

        fn mac(account: &str) -> ServerInfo {
            ServerInfo { icloud_account: Some(account.into()), ..info() }
        }

        fn kept(why: &str) -> String {
            format!("Not sent: {why}")
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_written_for_one_mac_does_not_leave_through_another() {
            for (account, elsewhere) in [("me", true), ("you", false)] {
                let dir = crate::dedupe::tests::TestDir::new("another-mac");
                let cache = || Some(Arc::new(StateCache::new(&dir.join("cache"))));
                let first = FakeTransport::new(vec![chat("a", 1000)]);
                let store = started(&first, StoreOptions { cache: cache(), warm_chats: Some(0), ..options() }).await;
                offline(&first);
                settle(&store).await;
                store.send("a", "for the first", None);
                store.stop().await;

                let second = FakeTransport::new(vec![chat("b", 1000)]);
                second.lock().server_info = mac(account);
                second.lock().elsewhere = elsewhere;
                let store = started(&second, StoreOptions { cache: cache(), warm_chats: Some(0), ..options() }).await;
                until("the verdict", || store.pending_sends() == 0).await;
                assert!(second.lock().send_calls.is_empty() && first.lock().send_calls.is_empty());
                // Where the user finds it, although this Mac has no such chat.
                store.refresh_chats().await.unwrap();
                assert!(store.state().chat("a").is_some());
                assert_eq!(errors(&store, "a"), [("for the first".to_owned(), kept(MAC_OTHER))]);
                store.stop().await;

                let store = started(&second, StoreOptions { cache: cache(), warm_chats: Some(0), ..options() }).await;
                settle(&store).await;
                assert!(second.lock().send_calls.is_empty());
                let failed = store.state().messages["a"].iter().find(|row| row.error.is_some()).unwrap().guid.clone();
                store.retry("a", &failed);
                until("the send", || store.pending_sends() == 0).await;
                assert_eq!(second.lock().send_calls, ["for the first"]);
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_chat_with_a_send_in_it_is_listed_whatever_the_mac_and_the_cache_know_of_it() {
            const PERSON: &str = "iMessage;-;+15555550101";
            const GROUP: &str = "iMessage;+;chat1";
            for chats_lost in [false, true] {
                let dir = crate::dedupe::tests::TestDir::new("unlisted");
                let options = || StoreOptions {
                    cache: Some(Arc::new(StateCache::new(&dir.join("cache")))),
                    warm_chats: Some(0),
                    ..options()
                };
                let first = FakeTransport::new(vec![chat(PERSON, 1000), chat(GROUP, 900)]);
                let store = started(&first, options()).await;
                offline(&first);
                settle(&store).await;
                store.send(PERSON, "to one", None);
                store.send(GROUP, "to all", None);
                store.stop().await;
                if chats_lost {
                    let file = dir.join("cache/state.json");
                    let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                    state["chats"] = serde_json::json!(9);
                    std::fs::write(&file, state.to_string()).unwrap();
                }

                let second = FakeTransport::new(vec![chat("b", 5000)]);
                (second.lock().elsewhere, second.lock().server_info) = (true, mac("you"));
                let store = started(&second, options()).await;
                until("the verdicts", || store.pending_sends() == 0).await;
                let listed = || {
                    let state = store.state();
                    let mut listed: Vec<String> =
                        conversation_chats(&state).iter().map(|chat| chat.guid.clone()).collect();
                    listed.sort();
                    listed
                };
                assert_eq!(listed(), ["b", GROUP, PERSON]);
                store.refresh_chats().await.unwrap();
                second.emit(TransportEvent::ChatRemoved { chat_guid: PERSON.into() });
                settle(&store).await;
                assert_eq!(listed(), ["b", GROUP, PERSON]);
                if chats_lost {
                    assert_eq!(
                        store.state().chat(PERSON).map(|chat| crate::chat_title(chat)).as_deref(),
                        Some("+15555550101")
                    );
                    assert_eq!(
                        store.state().chat(GROUP).map(|chat| (chat.is_group, chat.participants.len())),
                        Some((true, 0))
                    );
                }
                assert_eq!((errors(&store, PERSON).len(), errors(&store, GROUP).len()), (1, 1));

                store.discard(PERSON, &temps(&store)[0]);
                store.discard(GROUP, &temps(&store)[1]);
                until("the disk", || temps(&store).is_empty()).await;
                store.refresh_chats().await.unwrap();
                assert_eq!(listed(), ["b"]);

                offline(&second);
                settle(&store).await;
                store.send(PERSON, "again", None);
                assert_eq!(listed(), ["b", PERSON]);
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn looks_at_the_server_before_everything_that_leaves() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let calls = || {
                let fake = transport.lock();
                (fake.info_calls, fake.send_calls.len())
            };
            let store = started(&transport, options()).await;
            for text in ["one", "two"] {
                store.send("a", text, None);
                settle(&store).await;
            }
            assert_eq!(calls(), (2, 2));
            offline(&transport);
            settle(&store).await;
            store.send("a", "three", None);
            // The same address, and another Mac behind it.
            transport.lock().elsewhere = true;
            online(&transport);
            settle(&store).await;
            assert_eq!((calls(), store.pending_sends()), ((3, 2), 0));
            assert_eq!(errors(&store, "a"), [("three".to_owned(), kept(MAC_OTHER))]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn another_account_is_noticed_on_a_connection_that_never_dropped() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Network]);
            store.send("a", "lost", None);
            store.send("a", "after it", None);
            settle(&store).await;
            transport.lock().server_info = mac("you");
            run_out(&store).await;
            assert_eq!(transport.lock().send_calls, ["lost"]);
            // What had left already is not taken back.
            assert_eq!(
                errors(&store, "a"),
                [("lost".to_owned(), SEND_UNCONFIRMED.to_owned()), ("after it".to_owned(), kept(MAC_OTHER))]
            );
            assert_eq!(store.state().server.as_ref().unwrap().icloud_account.as_deref(), Some("you"));
            store.send("a", "for them", None);
            settle(&store).await;
            assert_eq!(transport.lock().send_calls, ["lost", "for them"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_file_that_cannot_be_read_holds_up_its_own_chat_for_a_while_and_no_other() {
            let dir = crate::dedupe::tests::TestDir::new("hanging-file");
            let file = dir.join("clip.mov");
            std::fs::write(&file, b"frames").unwrap();
            let transport = FakeTransport::new(vec![chat("a", 1000), chat("b", 900)]);
            transport.lock().hanging_files.push(file.clone());
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.send_attachment("a", &file, None);
            store.send("a", "after it", None);
            store.send("b", "elsewhere", None);
            until("the other chat", || transport.lock().send_calls == ["elsewhere"]).await;
            tokio::time::sleep(PREPARE_LIMIT / 2).await;
            settle(&store).await;
            assert_eq!((transport.lock().send_calls.len(), store.pending_sends(), errors(&store, "a")), (1, 2, vec![]));
            assert_eq!(transport.lock().prepare_calls.len(), 1);

            tokio::time::sleep(PREPARE_LIMIT / 2).await;
            until("the rest of the chat", || store.pending_sends() == 0).await;
            assert_eq!(transport.lock().send_calls, ["elsewhere", "after it"]);
            let failed = store.state().messages["a"].iter().find(|row| row.error.is_some()).cloned().unwrap();
            assert_eq!(failed.error.as_deref(), Some(kept(FILE_SLOW).as_str()));

            transport.lock().hanging_files.clear();
            store.retry("a", &failed.guid);
            until("another try", || store.pending_sends() == 0).await;
            assert_eq!((transport.lock().send_calls.len(), errors(&store, "a")), (3, vec![]));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn one_file_at_a_time_is_in_memory_whatever_the_number_of_chats() {
            let dir = crate::dedupe::tests::TestDir::new("one-file");
            let file = |name: &str| {
                std::fs::write(dir.join(name), b"frames").unwrap();
                dir.join(name)
            };
            let (slow, next, last) = (file("slow.mov"), file("next.mov"), file("last.mov"));
            let transport = FakeTransport::new(vec![chat("a", 1000), chat("b", 900), chat("c", 800), chat("d", 700)]);
            transport.lock().hanging_files.push(slow.clone());
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            for (chat, file) in [("a", &slow), ("b", &next), ("c", &last)] {
                store.send_attachment(chat, file, None);
            }
            store.send("d", "text", None);
            until("the text", || transport.lock().send_calls == ["text"]).await;
            settle(&store).await;
            assert_eq!(transport.lock().prepare_calls, std::slice::from_ref(&slow));

            transport.lock().send_delay_ms = 60_000;
            tokio::time::sleep(PREPARE_LIMIT).await;
            until("the next file", || transport.lock().send_calls.len() == 2).await;
            settle(&store).await;
            assert_eq!(transport.lock().prepare_calls, [slow.clone(), next.clone()]);
            transport.lock().send_delay_ms = 0;
            tokio::time::sleep(Duration::from_secs(60)).await;
            until("the last file", || store.pending_sends() == 0).await;
            assert_eq!(transport.lock().prepare_calls, [slow, next, last]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_file_still_being_read_at_quit_is_read_again_by_the_next_launch() {
            let dir = crate::dedupe::tests::TestDir::new("hanging-quit");
            let file = dir.join("clip.mov");
            std::fs::write(&file, b"frames").unwrap();
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().hanging_files.push(file.clone());
            let launch = || {
                started(
                    &transport,
                    StoreOptions {
                        cache: Some(Arc::new(StateCache::new(&dir.join("cache")))),
                        warm_chats: Some(0),
                        ..options()
                    },
                )
            };
            let store = launch().await;
            store.send_attachment("a", &file, None);
            until("the file", || !transport.lock().prepare_calls.is_empty()).await;
            store.stop().await;
            settle(&store).await;
            assert_eq!(Arc::strong_count(&store.inner), 1);
            drop(store);

            transport.lock().hanging_files.clear();
            let store = launch().await;
            until("the send", || store.pending_sends() == 0).await;
            assert_eq!((transport.lock().send_calls.len(), errors(&store, "a")), (1, vec![]));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn an_echo_that_comes_before_the_request_exists_does_not_take_its_place() {
            let dir = crate::dedupe::tests::TestDir::new("early-echo");
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let cache = Some(Arc::new(StateCache::new(&dir.join("cache"))));
            let store = started(&transport, StoreOptions { cache, warm_chats: Some(0), ..options() }).await;
            offline(&transport);
            settle(&store).await;
            store.send("a", "mine", None);
            until("the disk", || {
                std::fs::read_to_string(dir.join("cache/state.json")).is_ok_and(|state| state.contains("mine"))
            })
            .await;
            let busy = store.inner.options.cache.as_ref().unwrap().hold().await;
            online(&transport);
            settle(&store).await;
            assert!(matches!(store.inner.private.lock().outbox[0].state, SendState::Attempted { .. }));
            assert!(transport.lock().send_calls.is_empty());
            let temp_guid = temps(&store).pop();
            transport.emit(TransportEvent::Message(Message { temp_guid, ..message("a", "not mine", now_ms(), true) }));
            settle(&store).await;
            assert_eq!(
                (store.pending_sends(), texts(&store, "a")),
                (1, vec!["mine".to_owned(), "not mine".to_owned()])
            );
            drop(busy);
            until("the send", || store.pending_sends() == 0).await;
            assert_eq!(transport.lock().send_calls, ["mine"]);
            assert_eq!(texts(&store, "a").len(), 2);
            store.stop().await;
        }

        /// A send of `a` that is being written down as attempted, by a disk that takes until the guard is gone.
        async fn writing(
            transport: &Arc<FakeTransport>,
            dir: &crate::dedupe::tests::TestDir,
        ) -> (MessagesStore, tokio::sync::OwnedMutexGuard<()>) {
            let cache = Some(Arc::new(StateCache::new(&dir.join("cache"))));
            let store = started(transport, StoreOptions { cache, warm_chats: Some(0), ..options() }).await;
            offline(transport);
            settle(&store).await;
            store.send("a", "careful", None);
            until("the disk", || {
                std::fs::read_to_string(dir.join("cache/state.json")).is_ok_and(|state| state.contains("careful"))
            })
            .await;
            let busy = store.inner.options.cache.as_ref().unwrap().hold().await;
            online(transport);
            settle(&store).await;
            assert!(matches!(store.inner.private.lock().outbox[0].state, SendState::Attempted { .. }));
            (store, busy)
        }

        #[tokio::test(start_paused = true)]
        async fn a_server_that_looks_different_once_the_attempt_is_written_down_is_sent_nothing() {
            type Change = fn(&mut Fake);
            let changes: [(Change, String); 4] = [
                (|fake| fake.server_info = mac("you"), kept(MAC_OTHER)),
                (|fake| fake.elsewhere = true, kept(MAC_OTHER)),
                (|fake| fake.server_info.icloud_account = None, kept(MAC_SILENT)),
                (|fake| fake.info_failure = Some(TransportError::Network("timed out".into())), kept("timed out")),
            ];
            for (change, error) in changes {
                let dir = crate::dedupe::tests::TestDir::new("changes");
                let transport = FakeTransport::new(vec![chat("a", 1000)]);
                let (store, busy) = writing(&transport, &dir).await;
                change(&mut transport.lock());
                drop(busy);
                until("the verdict", || store.pending_sends() == 0).await;
                assert!(transport.lock().send_calls.is_empty());
                assert_eq!(errors(&store, "a"), [("careful".to_owned(), error)]);
                assert!(matches!(
                    store.inner.private.lock().outbox[0].state,
                    SendState::Failed { attempted: false, .. }
                ));
                // Nothing brings it back but the user.
                {
                    let mut fake = transport.lock();
                    (fake.server_info, fake.elsewhere, fake.info_failure) = (mac("me"), false, None);
                }
                offline(&transport);
                online(&transport);
                settle(&store).await;
                assert!(transport.lock().send_calls.is_empty());
                let failed = temps(&store).pop().unwrap();
                store.retry("a", &failed);
                until("the send", || store.pending_sends() == 0).await;
                assert_eq!(
                    (transport.lock().send_calls.clone(), errors(&store, "a")),
                    (vec!["careful".to_owned()], vec![])
                );
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_quit_while_the_mac_is_asked_who_it_is_leaves_the_send_for_the_next_launch() {
            let dir = crate::dedupe::tests::TestDir::new("asked-at-quit");
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let (store, busy) = writing(&transport, &dir).await;
            transport.lock().info_delay_ms = 3_600_000;
            let asked = transport.lock().info_calls;
            drop(busy);
            until("the question", || transport.lock().info_calls > asked).await;
            store.stop().await;
            assert!(transport.lock().send_calls.is_empty());
            transport.lock().info_delay_ms = 0;
            let cache = Some(Arc::new(StateCache::new(&dir.join("cache"))));
            let store = started(&transport, StoreOptions { cache, warm_chats: Some(0), ..options() }).await;
            until("the send", || store.pending_sends() == 0).await;
            assert_eq!(
                (transport.lock().send_calls.clone(), errors(&store, "a")),
                (vec!["careful".to_owned()], vec![])
            );
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn another_try_goes_once_to_the_mac_that_is_there_now() {
            type Change = fn(&mut Fake);
            let changes: [Change; 2] = [|fake| fake.server_info = mac("you"), |fake| fake.elsewhere = true];
            for change in changes {
                let transport = FakeTransport::new(vec![chat("a", 1000)]);
                let store = started(&transport, options()).await;
                let meant = store.inner.marks(&store.state());
                change(&mut transport.lock());
                store.send("a", "hello", None);
                until("the verdict", || store.pending_sends() == 0).await;
                settle(&store).await;
                store.retry("a", &temps(&store)[0]);
                until("the new name", || store.inner.private.lock().outbox.front().is_none_or(|item| !item.rebinding))
                    .await;
                assert!(
                    store
                        .inner
                        .private
                        .lock()
                        .outbox
                        .front()
                        .is_none_or(|item| item.marks.is_some() && item.marks != meant)
                );
                until("the send", || store.pending_sends() == 0).await;
                assert_eq!(
                    (transport.lock().send_calls.clone(), errors(&store, "a")),
                    (vec!["hello".to_owned()], vec![])
                );
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_request_that_never_left_is_not_made_again() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Refused]);
            store.send("a", "hello", None);
            run_out(&store).await;
            online(&transport);
            settle(&store).await;
            assert_eq!((transport.lock().send_calls.len(), store.pending_sends()), (1, 0));
            assert_eq!(errors(&store, "a"), [("hello".to_owned(), kept("connection refused"))]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_put_back_after_another_account_was_seen_is_checked_like_any_other() {
            let transport = FakeTransport::new(vec![chat("a", 1000), chat("b", 900)]);
            let store = started(&transport, options()).await;
            offline(&transport);
            settle(&store).await;
            store.send("a", "for me", None);
            let withdrawn = store.inner.private.lock().outbox.pop_front().unwrap();
            transport.lock().server_info = mac("you");
            online(&transport);
            settle(&store).await;
            store.send("b", "for you", None);
            settle(&store).await;
            assert_eq!(errors(&store, "b"), [("for you".to_owned(), kept(MAC_OTHER))]);
            store.inner.private.lock().outbox.push_back(withdrawn);
            store.flush_outbox().await;
            assert_eq!(errors(&store, "a"), [("for me".to_owned(), kept(MAC_OTHER))]);
            assert!(transport.lock().send_calls.is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_mac_that_moved_or_was_updated_gets_what_was_written_for_it() {
            let dir = crate::dedupe::tests::TestDir::new("moved");
            let cache = || Some(Arc::new(StateCache::new(&dir.join("cache"))));
            let first = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&first, StoreOptions { cache: cache(), warm_chats: Some(0), ..options() }).await;
            offline(&first);
            settle(&store).await;
            store.send("a", "for the mac", None);
            store.stop().await;

            let second = FakeTransport::new(vec![chat("a", 1000)]);
            second.lock().server_info =
                ServerInfo { version: "newer".into(), macos_version: Some("16.0".into()), ..mac("me") };
            let store = started(&second, StoreOptions { cache: cache(), warm_chats: Some(0), ..options() }).await;
            until("the send", || store.pending_sends() == 0).await;
            assert_eq!(second.lock().send_calls, ["for the mac"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_mac_without_an_account_or_a_message_to_tell_it_by_does_not_look_the_same() {
            for nameless in ["account", "table"] {
                let transport = FakeTransport::new(vec![chat("a", 1000)]);
                if nameless == "account" {
                    transport.lock().server_info.icloud_account = None;
                }
                let store = started(&transport, options()).await;
                if nameless == "table" {
                    store.inner.state.write().cursor = Some(RowCursor { row: 0, guid: None });
                }
                store.send("a", "whose", None);
                until("the verdict", || store.pending_sends() == 0).await;
                assert_eq!(errors(&store, "a"), [("whose".to_owned(), kept(MAC_UNKNOWN))], "{nameless}");
                assert!(transport.lock().send_calls.is_empty());
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_that_does_not_say_what_it_was_written_for_waits_for_the_user() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            offline(&transport);
            settle(&store).await;
            store.send("a", "whose", None);
            store.inner.private.lock().outbox[0].marks = None;
            online(&transport);
            settle(&store).await;
            assert!(transport.lock().send_calls.is_empty());
            assert_eq!(errors(&store, "a"), [("whose".to_owned(), kept(MAC_UNKNOWN))]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_server_that_does_not_answer_the_check_leaves_nothing_stuck() {
            let transport = FakeTransport::new(vec![chat("a", 1000), chat("b", 900)]);
            let store = started(&transport, options()).await;
            transport.lock().info_failure =
                Some(TransportError::Server { status: 401, message: "Unauthorized".into() });
            store.send("a", "one", None);
            store.send("b", "two", None);
            run_out(&store).await;
            assert!(transport.lock().send_calls.is_empty());
            assert_eq!((store.pending_sends(), transport.lock().info_calls), (0, 2));
            assert_eq!((errors(&store, "a").len(), errors(&store, "b").len()), (1, 1));

            transport.lock().info_failure = None;
            let failed = store.state().messages["a"][0].guid.clone();
            store.retry("a", &failed);
            settle(&store).await;
            assert_eq!(transport.lock().send_calls, ["one"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_whose_connection_goes_while_it_is_written_down_stays_queued() {
            let dir = crate::dedupe::tests::TestDir::new("link");
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let (store, busy) = writing(&transport, &dir).await;
            offline(&transport);
            settle(&store).await;
            drop(busy);
            until("the queue", || store.inner.private.lock().outbox[0].state == SendState::Queued).await;
            assert_eq!(store.inner.private.lock().outbox[0].state, SendState::Queued);
            settle(&store).await;
            assert!(store.inner.private.lock().in_flight.is_none() && transport.lock().send_calls.is_empty());
            online(&transport);
            until("the send", || store.pending_sends() == 0).await;
            assert_eq!(transport.lock().send_calls, ["careful"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn what_is_written_in_a_chat_during_its_deletion_waits_for_the_answer() {
            for refused in [true, false] {
                let transport = FakeTransport::new(vec![chat("a", 1000), chat("b", 900)]);
                let store = started(&transport, options()).await;
                transport.lock().delete_failure =
                    refused.then(|| TransportError::Server { status: 500, message: "no".into() });
                transport.lock().action_delay_ms = 1000;
                let deleting = store.delete_chat("a");
                tokio::pin!(deleting);
                assert!(futures_util::poll!(deleting.as_mut()).is_pending());
                store.send("a", "since", None);
                store.send("b", "elsewhere", None);
                settle(&store).await;
                assert_eq!(
                    (transport.lock().send_calls.clone(), store.pending_sends()),
                    (vec!["elsewhere".to_owned()], 1)
                );
                deleting.await;
                until("the send", || store.pending_sends() == 0).await;
                assert_eq!(transport.lock().send_calls, ["elsewhere", "since"]);
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_failed_message_takes_its_preview_along_when_it_is_deleted() {
            let transport = FakeTransport::new(vec![chat("a", 1000), chat("b", 900)]);
            let earlier = message("b", "earlier", 900, false);
            transport.lock().messages.push(earlier.clone());
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.load_older("b", true).await;
            transport.lock().send_failures = VecDeque::from([Failure::Server, Failure::Server]);
            for guid in ["a", "b"] {
                store.send(guid, "refused", None);
            }
            settle(&store).await;
            assert!(store.state().chats.iter().all(|chat| chat.last_activity > 1000));
            for guid in ["a", "b"] {
                let failed = store.state().chat(guid).unwrap().last_message.clone().unwrap();
                assert_eq!(failed.text, "refused");
                store.discard(guid, &failed.guid);
            }
            settle(&store).await;
            {
                let state = store.state();
                let b = state.chat("b").unwrap();
                assert_eq!(
                    (b.last_message.as_ref().map(|last| last.guid.as_str()), b.last_activity),
                    (Some(earlier.guid.as_str()), 900)
                );
                let a = state.chat("a").unwrap();
                assert_eq!((a.last_message.as_ref(), a.last_activity), (None, 1000));
                assert_eq!(state.chats[0].guid, "a");
                let cached = snapshot_for_cache(&state, Vec::new(), HashMap::new());
                assert!(
                    cached
                        .chats
                        .iter()
                        .all(|chat| chat.last_message.as_ref().is_none_or(|last| last.text != "refused"))
                );
            }
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn the_same_words_from_another_device_do_not_stand_in_for_a_queued_send() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.emit(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None });
            settle(&store).await;
            store.send("a", "ok", None);
            transport.lock().messages.push(message("a", "ok", now_ms() - 60_000, true));
            transport.emit(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
            settle(&store).await;
            assert_eq!(transport.lock().send_calls, ["ok"]);
            assert_eq!(texts(&store, "a"), ["ok", "ok"]);
            assert_eq!(store.pending_sends(), 0);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn the_same_words_from_another_device_do_not_settle_a_send_the_server_names_later() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Network]);
            store.send("a", "ok", None);
            settle(&store).await;
            let temp_guid = store.state().messages["a"][0].temp_guid.clone();
            let (other, mine) = (message("a", "ok", now_ms(), true), message("a", "ok", now_ms() + 5, true));
            transport.emit(TransportEvent::Message(other.clone()));
            transport.emit(TransportEvent::Message(Message { temp_guid, ..mine.clone() }));
            settle(&store).await;
            let guids: Vec<String> = store.state().messages["a"].iter().map(|item| item.guid.clone()).collect();
            assert_eq!(guids, [other.guid, mine.guid]);
            assert_eq!(store.pending_sends(), 0);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn try_again_keeps_the_reply_and_leaves_the_composer_alone() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let earlier = message("a", "context", 500, false);
            transport.lock().messages.push(earlier.clone());
            let store = started(&transport, options()).await;
            transport.lock().send_failures = VecDeque::from([Failure::Server]);
            store.set_replying_to("a", Some(&earlier.guid));
            store.send("a", "refused", None);
            settle(&store).await;
            let refused = store.state().messages["a"].iter().find(|item| item.text == "refused").cloned().unwrap();
            assert_eq!(refused.error.as_deref(), Some("the server said no"));
            assert_eq!(refused.reply_to.as_deref(), Some(earlier.guid.as_str()));

            store.set_draft("a", "half typed");
            store.set_replying_to("a", Some(&earlier.guid));
            let mut events = store.events();
            store.retry("a", &refused.guid);
            let queued = store.state().messages["a"].iter().find(|item| item.text == "refused").cloned().unwrap();
            assert_eq!(queued.error, None);
            assert_eq!(queued.reply_to.as_deref(), Some(earlier.guid.as_str()));
            settle(&store).await;
            assert_eq!(transport.lock().reply_calls.last().cloned().flatten().as_deref(), Some(earlier.guid.as_str()));
            assert_eq!(store.state().drafts.get("a").map(String::as_str), Some("half typed"));
            assert_eq!(store.state().replying_to.get("a").map(String::as_str), Some(earlier.guid.as_str()));
            assert!(
                !drain(&mut events)
                    .iter()
                    .any(|event| matches!(event, StoreEvent::Draft(_) | StoreEvent::ComposerMode(_)))
            );
            store.stop().await;
        }
    }

    /// The table in CLAUDE.md, a row at a time: one send in every state, each in a chat of
    /// its own that goes by the name of its column.
    mod table {
        use super::*;

        const COLUMNS: [&str; 6] = ["queued", "in flight", "waiting", "unconfirmed", "refused", "never left"];
        const HOUR_MS: u64 = 3_600_000;

        struct Board {
            transport: Arc<FakeTransport>,
            store: MessagesStore,
            temps: HashMap<&'static str, String>,
            dir: crate::dedupe::tests::TestDir,
        }

        fn mac(account: &str) -> ServerInfo {
            ServerInfo { icloud_account: Some(account.into()), ..info() }
        }

        fn connection(status: ConnectionStatus) -> TransportEvent {
            TransportEvent::Connection { status, error: None }
        }

        impl Board {
            /// Offline, where the queued one stays that. The one in flight is answered after `answer_ms`.
            async fn new(answer_ms: u64) -> Self {
                let dir = crate::dedupe::tests::TestDir::new("table");
                let transport = FakeTransport::new(COLUMNS.iter().map(|column| chat(column, 1000)).collect());
                transport.lock().server_info = mac("me");
                let mut board = Self { store: Self::launch(&transport, &dir), transport, temps: HashMap::new(), dir };
                board.store.start().await;
                board.transport.lock().send_failures =
                    VecDeque::from([Failure::Network, Failure::Network, Failure::Server]);
                for column in ["waiting", "unconfirmed", "refused"] {
                    board.send(column).await;
                }
                board.end("unconfirmed", SendState::Unconfirmed);
                board.transport.lock().send_delay_ms = answer_ms;
                board.send("in flight").await;
                board.transport.emit(connection(ConnectionStatus::Offline));
                settle(&board.store).await;
                board.send("never left").await;
                board.end("never left", SendState::Failed { error: "nobody there".into(), attempted: false });
                board.send("queued").await;
                board.transport.lock().send_calls.clear();
                board.expect(COLUMNS);
                board.store.inner.save().await.unwrap();
                board
            }

            /// With the request that is under way cut short.
            async fn idle() -> Self {
                let board = Self::new(1).await;
                tokio::time::advance(Duration::from_millis(2)).await;
                settle(&board.store).await;
                board.transport.lock().send_delay_ms = 0;
                // A queue that is still at its last write would go on by itself once there is a connection.
                until("the queue to rest", || !board.store.inner.private.lock().flushing).await;
                board.expect(["queued", "confirmed", "waiting", "unconfirmed", "refused", "never left"]);
                board
            }

            fn launch(transport: &Arc<FakeTransport>, dir: &crate::dedupe::tests::TestDir) -> MessagesStore {
                let cache = Some(Arc::new(StateCache::new(&dir.join("cache"))));
                store_with(transport, StoreOptions { cache, warm_chats: Some(0), ..options() })
            }

            async fn send(&mut self, column: &'static str) {
                self.store.send(column, column, None);
                self.temps.insert(column, self.store.inner.private.lock().outbox.back().unwrap().temp_guid.clone());
                if self.store.online() {
                    until("the request", || self.sent().iter().any(|text| text == column)).await;
                }
                settle(&self.store).await;
            }

            fn end(&self, column: &str, end: SendState) {
                let item = self.item(column).unwrap();
                self.store.conclude(&item, end);
            }

            fn item(&self, column: &str) -> Option<OutboxItem> {
                self.store.inner.private.lock().outbox.iter().find(|item| item.temp_guid == self.temps[column]).cloned()
            }

            /// Where the send of `column` is by now, by the names of the columns.
            fn state(&self, column: &str) -> &'static str {
                let Some(item) = self.item(column) else {
                    let named = |row: &Arc<Message>| {
                        row.temp_guid.as_ref() == Some(&self.temps[column]) && row.guid != self.temps[column]
                    };
                    let confirmed = self.store.state().messages.values().flatten().any(named);
                    return if confirmed { "confirmed" } else { "gone" };
                };
                let row = self.store.state().find_message(column, &item.temp_guid).cloned();
                assert_eq!(row.expect(column).error, item.state.error(), "{column}");
                match item.state {
                    SendState::Queued => "queued",
                    SendState::Attempted { .. }
                        if self.store.inner.private.lock().in_flight.as_ref() == Some(&item.temp_guid) =>
                    {
                        "in flight"
                    }
                    SendState::Attempted { .. } => "waiting",
                    SendState::Unconfirmed => "unconfirmed",
                    SendState::Failed { attempted: true, .. } => "refused",
                    SendState::Failed { attempted: false, .. } => "never left",
                }
            }

            #[track_caller]
            fn expect(&self, states: [&str; 6]) {
                assert_eq!(COLUMNS.map(|column| self.state(column)), states);
            }

            fn rows(&self) -> [usize; 6] {
                COLUMNS.map(|column| texts(&self.store, column).len())
            }

            fn sent(&self) -> Vec<String> {
                self.transport.lock().send_calls.clone()
            }

            async fn emit(&self, event: TransportEvent) {
                self.transport.emit(event);
                settle(&self.store).await;
            }

            async fn pass(&self, time: Duration) {
                tokio::time::advance(time).await;
                settle(&self.store).await;
            }

            /// The launch after this one, on what is on disk. It has no connection yet.
            async fn relaunch(self) -> Self {
                self.store.stop().await;
                self.next().await
            }

            async fn next(self) -> Self {
                self.transport.lock().send_delay_ms = 0;
                let store = Self::launch(&self.transport, &self.dir);
                store.restore().await;
                store.spawn_event_loop();
                settle(&store).await;
                Self { store, ..self }
            }

            fn file(&self) -> PathBuf {
                self.dir.join("cache/state.json")
            }
        }

        #[tokio::test(start_paused = true)]
        async fn an_echo_with_our_temp_guid() {
            let board = Board::new(HOUR_MS).await;
            for column in COLUMNS {
                let temp_guid = Some(board.temps[column].clone());
                board
                    .emit(TransportEvent::Message(Message { temp_guid, ..message(column, "echo", now_ms(), true) }))
                    .await;
            }
            board.expect(["queued", "confirmed", "confirmed", "confirmed", "confirmed", "never left"]);
            assert_eq!(board.rows(), [2, 1, 1, 1, 1, 2]);
        }

        #[tokio::test(start_paused = true)]
        async fn an_echo_without_it() {
            let board = Board::new(HOUR_MS).await;
            for column in COLUMNS {
                board.emit(TransportEvent::Message(message(column, column, now_ms(), true))).await;
            }
            board.expect(COLUMNS);
            assert_eq!(board.rows(), [2; 6]);
        }

        #[tokio::test(start_paused = true)]
        async fn an_answer_with_a_message_while_offline() {
            let board = Board::new(1000).await;
            board.pass(Duration::from_secs(2)).await;
            board.expect(["queued", "confirmed", "waiting", "unconfirmed", "refused", "never left"]);
            assert_eq!(board.rows(), [1; 6]);
        }

        #[tokio::test(start_paused = true)]
        async fn an_answer_that_names_another_send() {
            for (named, becomes) in [
                ("queued", "queued"),
                ("waiting", "confirmed"),
                ("unconfirmed", "confirmed"),
                ("refused", "confirmed"),
                ("never left", "never left"),
            ] {
                let board = Board::new(1000).await;
                board.transport.lock().answer_names = Some(board.temps[named].clone());
                board.pass(Duration::from_secs(2)).await;
                board.expect(COLUMNS.map(|column| match column {
                    "in flight" => "waiting",
                    _ if column == named => becomes,
                    _ => column,
                }));
            }
        }

        #[tokio::test(start_paused = true)]
        async fn an_answer_with_a_message_another_send_has() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            store.send("a", "one", None);
            until("the first", || store.pending_sends() == 0).await;
            let first = store.state().messages["a"][0].clone();
            transport.lock().answer_guid = Some(first.guid.clone());
            store.send("a", "two", None);
            until("the second", || transport.lock().send_calls.len() == 2).await;
            settle(&store).await;
            assert_eq!(store.pending_sends(), 1);
            assert!(matches!(store.inner.private.lock().outbox[0].state, SendState::Attempted { .. }));
            assert_eq!(store.state().messages["a"][0], first);
            assert_eq!(texts(&store, "a"), ["one", "two"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn the_connection_comes_back() {
            let board = Board::idle().await;
            board.emit(connection(ConnectionStatus::Online)).await;
            until("the send", || board.item("queued").is_none()).await;
            board.expect(["confirmed", "confirmed", "waiting", "unconfirmed", "refused", "never left"]);
            assert_eq!(board.sent(), ["queued"]);
        }

        #[tokio::test(start_paused = true)]
        async fn another_mac_or_account_or_none_that_says_so() {
            for (here, elsewhere) in
                [(mac("you"), false), (mac("me"), true), (ServerInfo { icloud_account: None, ..mac("me") }, false)]
            {
                let board = Board::new(HOUR_MS).await;
                board.transport.lock().server_info = here.clone();
                board.emit(TransportEvent::Server(here.clone())).await;
                board.expect(COLUMNS);

                let board = Board::idle().await;
                {
                    let mut fake = board.transport.lock();
                    (fake.server_info, fake.elsewhere) = (here, elsewhere);
                }
                board.emit(connection(ConnectionStatus::Online)).await;
                until("the verdict", || board.state("queued") != "queued" && board.state("queued") != "in flight")
                    .await;
                board.expect(["never left", "confirmed", "waiting", "unconfirmed", "refused", "never left"]);
                assert!(board.sent().is_empty());
            }
        }

        #[tokio::test(start_paused = true)]
        async fn the_deadline() {
            let board = Board::new(HOUR_MS).await;
            for _ in 0..SEND_TEXT_TIMEOUT.as_secs() / 5 + 2 {
                board.pass(Duration::from_secs(5)).await;
            }
            board.expect(["queued", "in flight", "unconfirmed", "unconfirmed", "refused", "never left"]);
        }

        #[tokio::test(start_paused = true)]
        async fn a_clock_that_was_turned() {
            for (left, waiting) in [(-1, "unconfirmed"), (24 * HOUR_MS as Millis, "waiting")] {
                let board = Board::new(HOUR_MS).await;
                let shifted = SendState::Attempted { deadline: now_ms() + left };
                board
                    .store
                    .inner
                    .private
                    .lock()
                    .outbox
                    .iter_mut()
                    .find(|item| item.temp_guid == board.temps["waiting"])
                    .unwrap()
                    .state = shifted;
                board.pass(SEND_POLL).await;
                board.expect(["queued", "in flight", waiting, "unconfirmed", "refused", "never left"]);
                if let Some(SendState::Attempted { deadline }) = board.item("waiting").map(|item| item.state) {
                    assert!(deadline <= now_ms() + SEND_TEXT_TIMEOUT.as_millis() as Millis);
                }
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_disk_that_refuses_what_became_of_a_send_gets_it_later() {
            let board = Board::idle().await;
            let on_disk = || {
                let state: CachedState = serde_json::from_slice(&std::fs::read(board.file()).unwrap()).unwrap();
                state.outbox.into_iter().map(|item| item.temp_guid).collect::<Vec<_>>()
            };
            let cache = board.store.inner.options.cache.as_ref().unwrap();
            let writing = cache.hold().await;
            let temp_guid = Some(board.temps["waiting"].clone());
            board
                .emit(TransportEvent::Message(Message { temp_guid, ..message("waiting", "echo", now_ms(), true) }))
                .await;
            board.expect(["queued", "confirmed", "confirmed", "unconfirmed", "refused", "never left"]);
            // The write every change asks for is waiting for the disk by now as well, and fails with the rest.
            board.pass(Duration::from_secs(3)).await;
            let kept = std::fs::read(board.file()).unwrap();
            std::fs::remove_dir_all(board.dir.join("cache")).unwrap();
            std::fs::write(board.dir.join("cache"), b"in the way").unwrap();
            drop(writing);
            let writing = cache.hold().await;
            settle(&board.store).await;
            std::fs::remove_file(board.dir.join("cache")).unwrap();
            std::fs::create_dir(board.dir.join("cache")).unwrap();
            std::fs::write(board.file(), kept).unwrap();
            drop(writing);
            settle(&board.store).await;
            assert_eq!(on_disk().len(), 5);
            board.pass(Duration::from_secs(3)).await;
            until("the disk", || on_disk().len() == 4 && !on_disk().contains(&board.temps["waiting"])).await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_crash_and_the_launch_after_it() {
            let board = Board::new(HOUR_MS).await;
            let left = std::fs::read(board.file()).unwrap();
            board.store.stop().await;
            std::fs::write(board.file(), left).unwrap();
            let board = board.next().await;
            board.expect(["queued", "waiting", "waiting", "unconfirmed", "refused", "never left"]);

            // The attempt is on disk by the time the request arrives.
            board.emit(connection(ConnectionStatus::Online)).await;
            until("the send", || board.item("queued").is_none()).await;
            board.transport.lock().send_delay_ms = HOUR_MS;
            board.store.send("queued", "next", None);
            until("the request", || board.sent().last().is_some_and(|text| text == "next")).await;
            let state: CachedState = serde_json::from_slice(&std::fs::read(board.file()).unwrap()).unwrap();
            assert!(matches!(state.outbox.last().unwrap().state, SendState::Attempted { .. }));
        }

        #[tokio::test(start_paused = true)]
        async fn a_quit_and_the_launch_after_it() {
            for (answer_ms, in_flight) in [(STOP_GRACE.as_millis() as u64 / 2, "gone"), (HOUR_MS, "waiting")] {
                let board = Board::new(answer_ms).await.relaunch().await;
                board.expect(["queued", in_flight, "waiting", "unconfirmed", "refused", "never left"]);
                board.store.send("queued", "typed since", None);
                board.transport.lock().server_info = mac("me");
                board.emit(connection(ConnectionStatus::Online)).await;
                until("the sends", || board.sent().len() == 2).await;
                assert_eq!(board.sent(), ["queued", "typed since"]);
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_launch_that_finds_the_message_among_the_cached_ones() {
            let board = Board::new(HOUR_MS).await;
            board.store.stop().await;
            let mut state: CachedState = serde_json::from_slice(&std::fs::read(board.file()).unwrap()).unwrap();
            for column in COLUMNS {
                let named =
                    Message { temp_guid: Some(board.temps[column].clone()), ..message(column, column, now_ms(), true) };
                state.messages.insert(column.into(), vec![Arc::new(named)]);
            }
            std::fs::write(board.file(), serde_json::to_vec(&state).unwrap()).unwrap();
            let board = board.next().await;
            board.expect(["queued", "confirmed", "confirmed", "confirmed", "confirmed", "never left"]);
        }

        #[tokio::test(start_paused = true)]
        async fn a_state_file_that_is_damaged_around_the_sends() {
            let board = Board::new(HOUR_MS).await;
            board.store.stop().await;
            let mut state: serde_json::Value = serde_json::from_slice(&std::fs::read(board.file()).unwrap()).unwrap();
            state["messages"] = serde_json::json!("lost");
            std::fs::write(board.file(), state.to_string()).unwrap();
            let board = board.next().await;
            board.expect(["queued", "waiting", "waiting", "unconfirmed", "refused", "never left"]);
        }

        #[tokio::test(start_paused = true)]
        async fn another_agent() {
            let board = Board::new(HOUR_MS).await;
            board.store.set_agent(Some(AgentConfig { url: "http://127.0.0.1:1".into(), token: "next".into() }));
            settle(&board.store).await;
            assert_eq!(
                board.store.inner.agent.read().as_ref().map(|agent| agent.config().token.clone()).as_deref(),
                Some("next")
            );
            board.expect(COLUMNS);
        }

        #[tokio::test(start_paused = true)]
        async fn try_again_and_delete() {
            for again in [true, false] {
                let board = Board::new(HOUR_MS).await;
                board.emit(TransportEvent::Server(mac("you"))).await;
                for column in COLUMNS {
                    if again {
                        board.store.retry(column, &board.temps[column])
                    } else {
                        board.store.discard(column, &board.temps[column])
                    }
                }
                until("the disk", || again || COLUMNS[3..].iter().all(|column| board.item(column).is_none())).await;
                board.expect(["queued", "in flight", "waiting", "gone", "gone", "gone"]);
                assert_eq!(board.rows(), if again { [1; 6] } else { [1, 1, 1, 0, 0, 0] });
                let private = board.store.inner.private.lock();
                let new: Vec<_> =
                    private.outbox.iter().skip_while(|item| item.temp_guid != board.temps["queued"]).skip(1).collect();
                assert_eq!(new.len(), if again { 3 } else { 0 });
                assert!(new.iter().all(|item| item.state == SendState::Queued
                    && item.marks.as_ref().is_some_and(|marks| marks.account == "you")));
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_chat_that_leaves_the_servers_list() {
            let board = Board::new(HOUR_MS).await;
            board.transport.lock().chats.clear();
            board.store.refresh_chats().await.unwrap();
            for column in COLUMNS {
                board.emit(TransportEvent::ChatRemoved { chat_guid: column.into() }).await;
            }
            board.expect(COLUMNS);
            assert_eq!(board.store.state().chats.len(), 6);
        }

        #[tokio::test(start_paused = true)]
        async fn a_deleted_chat() {
            let board = Board::new(HOUR_MS).await;
            for column in COLUMNS {
                board.store.inner.update(|state, _| state.error = None);
                board.store.delete_chat(column).await;
                assert_eq!(board.store.state().error.as_deref(), Some(DELETE_UNSENT), "{column}");
            }
            board.expect(COLUMNS);
            assert_eq!((board.store.state().chats.len(), board.rows()), (6, [1; 6]));
            assert!(board.transport.lock().delete_calls.is_empty());
        }
    }

    /// The outbox against the server's own routes, over HTTP.
    mod outbox {
        use super::*;
        use crate::bluebubbles::{BlueBubblesOptions, BlueBubblesTransport};
        use crate::testing::{Request, Response, Server, serve_kept_alive};
        use serde_json::{Value, json};

        enum Fate {
            /// The message goes out and the connection drops before the answer.
            AnswerLost,
            /// The connection drops while the server is still at it.
            UnderWay,
            /// The message goes out, and the answer points to where nobody listens.
            Redirected,
        }

        #[derive(Default)]
        struct Mac {
            rows: Vec<Value>,
            /// The temp guid of the send the server is still at.
            working: Option<String>,
            next: VecDeque<Fate>,
            sends: Vec<String>,
            uploads: Vec<Vec<u8>>,
            /// A file that is cut short once somebody asks who this is.
            cuts: Option<PathBuf>,
            /// Who is signed in, `me` unless somebody else.
            account: Option<String>,
            /// The message at the row the app goes by, `first` unless it is another Mac.
            first: Option<String>,
            /// The login of its newest iMessage chat.
            imessage: Option<String>,
            /// What it says about itself that is not looked at.
            host: Option<String>,
            private_api: bool,
            /// Which generations of its API it speaks.
            api_versions: Vec<u32>,
            /// What it says to a deletion, instead of that it worked.
            deletion: Option<fn() -> Response>,
            /// Takes what it has no answer to and says nothing.
            hangs_up: bool,
            /// From this connection on the address leads to somebody else's Mac. The ones before stay open.
            moved: Option<usize>,
        }

        impl Mac {
            fn deliver(&mut self, text: &str) {
                self.working = None;
                let guid = format!("row-{}", self.rows.len());
                self.rows.push(json!({ "guid": guid, "text": text, "dateCreated": now_ms(), "isFromMe": true, "chats": [{ "guid": "a" }] }));
            }

            fn send(&mut self, request: &Request) -> Response {
                let body = String::from_utf8_lossy(&request.body).into_owned();
                let text = request.json()["message"].as_str().unwrap_or_default().to_owned();
                self.sends.push(text.clone());
                if request.path().ends_with("attachment") {
                    self.uploads.push(request.body.clone());
                }
                if self.working.as_ref().is_some_and(|temp| body.contains(temp)) {
                    let message = "Message is already queued to be sent!";
                    return Response::json(
                        400,
                        json!({ "status": 400, "message": "Bad Request", "error": { "message": message } }),
                    );
                }
                match self.next.pop_front() {
                    Some(Fate::AnswerLost) => {
                        self.deliver(&text);
                        Response::lost()
                    }
                    Some(Fate::Redirected) => {
                        self.deliver(&text);
                        Response::redirect(303, "http://127.0.0.1:1/")
                    }
                    Some(Fate::UnderWay) => {
                        let start = body.find("temp-").unwrap();
                        self.working = Some(
                            body[start..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect(),
                        );
                        Response::lost()
                    }
                    None => {
                        self.deliver(&text);
                        Response::json(200, json!({ "status": 200, "message": "Success", "data": self.rows.last() }))
                    }
                }
            }
        }

        struct Fixture {
            mac: Arc<Mutex<Mac>>,
            server: Server,
            dir: crate::dedupe::tests::TestDir,
            /// Tokio moves a paused clock on by itself unless a blocking task is running.
            _still: std::sync::mpsc::Sender<()>,
        }

        impl Fixture {
            async fn new(fates: impl IntoIterator<Item = Fate>) -> Self {
                let (still, held) = std::sync::mpsc::channel::<()>();
                tokio::task::spawn_blocking(move || held.recv());
                let mac = Arc::new(Mutex::new(Mac { next: fates.into_iter().collect(), ..Mac::default() }));
                let shared = mac.clone();
                let server = serve_kept_alive(move |request| match request.path() {
                    "/api/v1/message/text" | "/api/v1/message/attachment" => shared.lock().send(request),
                    "/api/v1/server/info" => {
                        let moved = shared.lock().moved.is_some_and(|moved| request.connection >= moved);
                        let account = if moved { Some("you".to_owned()) } else { shared.lock().account.clone() }.unwrap_or_else(|| "me".into());
                        if let Some(file) = shared.lock().cuts.take() {
                            std::fs::write(file, b"cut").unwrap();
                        }
                        let host = shared.lock().host.clone().unwrap_or_else(|| "me@mac.home".into());
                        let account = (account != "nobody").then_some(account);
                        let imessage = shared.lock().imessage.clone();
                        let private_api = shared.lock().private_api;
                        let api_versions = shared.lock().api_versions.clone();
                        let data = json!({
                            "computer_id": host, "server_version": host, "detected_icloud": account, "detected_imessage": imessage,
                            "private_api": private_api, "helper_connected": private_api, "api_versions": api_versions, "os_version": "15.6",
                        });
                        Response::json(200, json!({ "status": 200, "data": data }))
                    }
                    "/api/v1/message/query" if request.json()["where"][0]["statement"] == "message.ROWID = :row" => {
                        let guid = shared.lock().first.clone().unwrap_or_else(|| "first".into());
                        let row = json!({ "originalROWID": 1, "guid": guid, "dateCreated": 1, "isFromMe": false });
                        Response::json(200, json!({ "status": 200, "data": [row], "metadata": { "total": 1 } }))
                    }
                    "/api/v1/message/react" if shared.lock().private_api => {
                        let body = request.json();
                        let name = body["reaction"].as_str().unwrap_or_default().trim_start_matches('-').to_owned();
                        let any = shared.lock().api_versions.contains(&2) && name == "emoji" && body["emoji"].is_string();
                        if any || TapbackKind::NAMED.iter().any(|kind| kind.as_str() == name) {
                            Response::json(200, json!({ "status": 200, "message": "Reaction sent!", "data": {} }))
                        } else {
                            Response::json(400, json!({ "status": 400, "message": "Bad Request", "error": { "message": "The selected reaction is invalid." } }))
                        }
                    }
                    path if path.starts_with("/api/v1/chat/") && request.method == "DELETE" => {
                        let refusal = shared.lock().deletion;
                        refusal.map_or_else(|| Response::json(200, json!({ "status": 200, "message": "Successfully deleted chat!" })), |answer| answer())
                    }
                    _ if shared.lock().hangs_up => Response::lost(),
                    _ => Response::json(404, json!({ "status": 404, "message": "Not Found" })),
                })
                .await;
                Self { mac, server, dir: crate::dedupe::tests::TestDir::new("outbox"), _still: still }
            }

            /// A store on whatever the one before left on disk.
            async fn store(&self) -> MessagesStore {
                let store = self.offline_store();
                store.restore().await;
                store.inner.state.write().cursor.get_or_insert(RowCursor { row: 1, guid: Some("first".into()) });
                store.handle(TransportEvent::Server(store.transport().server_info().await.unwrap()));
                store.handle(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
                store
            }

            fn offline_store(&self) -> MessagesStore {
                let transport = BlueBubblesTransport::new(
                    BlueBubblesOptions {
                        url: self.server.url.clone(),
                        password: "p".into(),
                        attachments_dir: self.dir.join("attachments"),
                    },
                    reqwest::Client::new(),
                );
                let cache = Arc::new(StateCache::new(&self.dir.join("cache")));
                MessagesStore::new(
                    Arc::new(transport),
                    StoreOptions { cache: Some(cache), ..options() },
                    tokio::runtime::Handle::current(),
                )
            }

            /// The texts of the sends on disk.
            fn on_disk(&self) -> Vec<String> {
                let Ok(bytes) = std::fs::read(self.dir.join("cache/state.json")) else { return Vec::new() };
                let state: CachedState = serde_json::from_slice(&bytes).unwrap();
                state.outbox.into_iter().map(|item| item.optimistic.text).collect()
            }

            fn sends(&self) -> usize {
                self.mac.lock().sends.len()
            }

            fn deletions(&self) -> usize {
                self.server.requests.lock().iter().filter(|request| request.method == "DELETE").count()
            }

            /// A store that lists `a`, on disk too.
            async fn store_with_chat(&self) -> MessagesStore {
                let store = self.store().await;
                store.handle(TransportEvent::Chat(chat("a", 1000)));
                store.inner.save().await.unwrap();
                store
            }
        }

        /// A row that is in the table and that no socket event names.
        #[tokio::test(start_paused = true)]
        async fn a_late_row_is_read_from_the_server_before_the_next_pass() {
            let (still, held) = std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || held.recv());
            let rows: Arc<Mutex<Vec<Value>>> = Arc::default();
            let table = rows.clone();
            let server = crate::testing::serve(move |request| {
                if request.path() != "/api/v1/message/query" {
                    return Response::json(404, json!({ "status": 404, "message": "Not Found" }));
                }
                let query = request.json();
                let args = &query["where"][0]["args"];
                let row = |row: &Value| row["originalROWID"].as_i64().unwrap();
                let wanted = |found: &Value| match (args["row"].as_i64(), args["after"].as_i64()) {
                    (Some(at), _) if query["where"][0]["statement"].as_str().unwrap().contains('=') => row(found) == at,
                    (Some(at), _) => row(found) > at,
                    (_, Some(after)) => row(found) > after && row(found) <= args["through"].as_i64().unwrap(),
                    _ => false,
                };
                let found: Vec<Value> = table.lock().iter().filter(|row| wanted(row)).cloned().collect();
                Response::json(200, json!({ "status": 200, "metadata": { "total": found.len() }, "data": found }))
            })
            .await;
            let transport = BlueBubblesTransport::new(
                BlueBubblesOptions {
                    url: server.url.clone(),
                    password: "p".into(),
                    attachments_dir: std::env::temp_dir(),
                },
                reqwest::Client::new(),
            );
            let store = MessagesStore::new(
                Arc::new(transport),
                StoreOptions { warm_chats: Some(0), ..StoreOptions::default() },
                tokio::runtime::Handle::current(),
            );
            store.handle(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
            store.handle(TransportEvent::Chat(chat("a", 1000)));
            {
                let mut state = store.inner.state.write();
                state.cursor = Some(RowCursor { row: 0, guid: None });
                state.reach.insert("a".into(), Reach::Whole);
            }
            store.inner.private.lock().caught_up = true;
            store.start_timers();
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
            let late = json!({ "originalROWID": 1, "guid": "late", "text": "late", "dateCreated": now_ms() - 240_000, "isFromMe": false, "chats": [{ "guid": "a" }] });
            rows.lock().push(late);
            tokio::time::advance(Duration::from_secs(6)).await;
            until("the late row", || texts(&store, "a") == ["late"]).await;
            store.stop().await;
            drop(still);
        }

        /// Everything that has ever made the app ask again.
        async fn stir(store: &MessagesStore) {
            let connection = |status| TransportEvent::Connection { status, error: None };
            for status in [ConnectionStatus::Online, ConnectionStatus::Offline, ConnectionStatus::Online] {
                store.handle(connection(status));
                store.reconcile().await;
            }
            for account in ["you", "me"] {
                store.handle(TransportEvent::Server(ServerInfo { icloud_account: Some(account.into()), ..info() }));
                store.reconcile().await;
            }
            for _ in 0..3 {
                tokio::time::advance(Duration::from_secs(45)).await;
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_deletion_that_did_not_certainly_work_leaves_the_chat_and_is_never_repeated() {
            type Answer = fn() -> Response;
            let answers: [(&str, Answer); 6] = [
                ("Not deleted", || Response::json(500, json!({ "status": 500, "message": "no" }))),
                ("Not deleted", || Response::json(403, json!({ "status": 403, "message": "no" }))),
                ("Not deleted", || Response::json(404, json!({ "status": 404, "message": "no" }))),
                (DELETE_UNCONFIRMED, Response::lost),
                (DELETE_UNCONFIRMED, || Response::redirect(307, "/api/v1/chat/a")),
                (DELETE_UNCONFIRMED, Response::never),
            ];
            for (case, (error, answer)) in answers.into_iter().enumerate() {
                let fixture = Fixture::new([]).await;
                let store = fixture.store_with_chat().await;
                fixture.mac.lock().deletion = Some(answer);
                let deleting = tokio::spawn({
                    let store = store.clone();
                    async move { store.delete_chat("a").await }
                });
                until("the request", || fixture.deletions() == 1).await;
                if case == 5 {
                    tokio::time::advance(Duration::from_secs(45)).await;
                }
                until("the end", || deleting.is_finished()).await;
                assert!(store.state().chat("a").is_some(), "{case}");
                assert!(
                    store.state().error.as_deref().is_some_and(|said| said.starts_with(error)),
                    "{case}: {:?}",
                    store.state().error
                );
                stir(&store).await;
                let store = relaunched(&fixture, store).await;
                stir(&store).await;
                assert_eq!(fixture.deletions(), 1, "{case}");
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_deletion_that_worked_is_on_disk_before_it_is_over() {
            let fixture = Fixture::new([]).await;
            let store = fixture.store_with_chat().await;
            let writing = store.inner.options.cache.as_ref().unwrap().hold().await;
            let deleting = tokio::spawn({
                let store = store.clone();
                async move { store.delete_chat("a").await }
            });
            until("the removal", || store.state().chat("a").is_none()).await;
            store.send("a", "since", None);
            stir(&store).await;
            assert!(!deleting.is_finished());
            assert_eq!((fixture.deletions(), fixture.sends()), (1, 0));
            drop(writing);
            until("the end", || deleting.is_finished()).await;
            let kept: CachedState =
                serde_json::from_slice(&std::fs::read(fixture.dir.join("cache/state.json")).unwrap()).unwrap();
            // What is left of it is what was written since.
            let left: Vec<_> = kept
                .chats
                .iter()
                .filter(|chat| chat.guid == "a")
                .map(|chat| chat.last_message.as_ref().map(|last| last.text.clone()))
                .collect();
            assert_eq!(left, [Some("since".to_owned())]);
            let store = relaunched(&fixture, store).await;
            stir(&store).await;
            assert_eq!(fixture.deletions(), 1);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_quit_or_a_crash_at_any_write_of_a_deletion_repeats_nothing() {
            for answered in [true, false] {
                let fixture = Fixture::new([]).await;
                let store = fixture.store_with_chat().await;
                let cache = fixture.dir.join("cache");
                fixture.mac.lock().deletion = (!answered).then_some(Response::never as fn() -> Response);
                crate::cache::crashes::watch(&cache);
                let deleting = tokio::spawn({
                    let store = store.clone();
                    async move { store.delete_chat("a").await }
                });
                until("the request", || fixture.deletions() == 1).await;
                crate::cache::crashes::note(&cache.join("state.json"));
                until("the end", || deleting.is_finished() || !answered).await;
                store.stop().await;
                until("the end", || deleting.is_finished()).await;
                crate::cache::crashes::note(&cache.join("state.json"));
                let crashes = crate::cache::crashes::taken(&cache);
                assert!(crashes.len() > if answered { 4 } else { 1 });
                for left in crashes {
                    left.put_back(&cache);
                    let store = fixture.store().await;
                    stir(&store).await;
                    assert_eq!(fixture.deletions(), 1);
                    store.stop().await;
                }
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_chat_with_anything_unsent_in_it_is_not_deleted() {
            let failed = |attempted| SendState::Failed { error: "no".into(), attempted };
            for state in [
                SendState::Queued,
                SendState::Attempted { deadline: now_ms() + 60_000 },
                SendState::Unconfirmed,
                failed(true),
                failed(false),
            ] {
                let fixture = Fixture::new([]).await;
                let store = fixture.store_with_chat().await;
                store.inner.private.lock().flushing = true;
                store.send("a", "unsent", None);
                store.inner.private.lock().outbox[0].state = state.clone();
                store.delete_chat("a").await;
                assert_eq!(store.state().error.as_deref(), Some(DELETE_UNSENT), "{state:?}");
                assert!(store.state().chat("a").is_some());
                assert_eq!((fixture.deletions(), store.inner.private.lock().outbox.len()), (0, 1));
                store.inner.private.lock().flushing = false;
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_deletion_is_not_asked_of_a_server_that_looks_different_or_without_a_connection() {
            for (case, error) in
                [("other", "Not deleted: this looks like another Mac or Apple Account"), ("offline", DELETE_OFFLINE)]
            {
                let fixture = Fixture::new([]).await;
                let store = fixture.store_with_chat().await;
                match case {
                    "other" => fixture.mac.lock().account = Some("you".into()),
                    _ => store.handle(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None }),
                }
                store.delete_chat("a").await;
                assert_eq!(store.state().error.as_deref(), Some(error));
                fixture.mac.lock().account = None;
                stir(&store).await;
                assert_eq!((fixture.deletions(), store.state().chat("a").is_some()), (0, true));
                store.stop().await;
            }
        }

        fn due(store: &MessagesStore) -> Option<tokio::time::Instant> {
            let private = store.inner.private.lock();
            let item = private.outbox.iter().find(|item| !item.state.over())?;
            match item.state {
                // The clock stays where it is until what became of the attempt is on disk.
                SendState::Attempted { deadline } if private.in_flight.is_none() && private.watching => {
                    let left = Duration::from_millis((deadline - now_ms()).max(1) as u64);
                    Some(tokio::time::Instant::now() + left.min(SEND_POLL))
                }
                _ => None,
            }
        }

        /// Until the send is through, failed, or put off to later.
        async fn turn(store: &MessagesStore) {
            until("the outbox to rest", || store.pending_sends() == 0 || due(store).is_some()).await;
        }

        async fn next_turn(store: &MessagesStore) {
            let wait = due(store).expect("a send that waits") - tokio::time::Instant::now();
            tokio::time::advance(wait).await;
            turn(store).await;
        }

        fn error(store: &MessagesStore) -> Option<String> {
            store.state().messages["a"].iter().find_map(|row| row.error.clone())
        }

        /// What the server says on the socket once it finds the message it was asked to send.
        fn name_it(store: &MessagesStore, guid: &str) {
            let temp_guid = store.inner.private.lock().outbox.front().map(|item| item.temp_guid.clone());
            store.apply_message(
                Message { guid: guid.into(), temp_guid, ..message("a", "once", now_ms(), true) },
                Arrival::Socket,
            );
        }

        async fn run_out(store: &MessagesStore) {
            turn(store).await;
            let latest = now_ms() + (2 * SEND_ATTACHMENT_TIMEOUT).as_millis() as Millis;
            while store.pending_sends() > 0 {
                assert!(now_ms() < latest, "a send that never ends");
                next_turn(store).await;
            }
        }

        async fn relaunched(fixture: &Fixture, store: MessagesStore) -> MessagesStore {
            store.stop().await;
            drop(store);
            fixture.store().await
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_the_server_is_still_at_goes_out_once_and_ends_with_its_deadline() {
            let fixture = Fixture::new([Fate::UnderWay]).await;
            let mut store = fixture.store().await;
            let began = now_ms();
            store.send("a", "once", None);
            store.send("a", "after", None);
            turn(&store).await;
            for _ in 0..8 {
                next_turn(&store).await;
            }
            assert_eq!((fixture.sends(), store.pending_sends(), error(&store)), (1, 2, None));

            // A relaunch does not start the clock again.
            store = relaunched(&fixture, store).await;
            turn(&store).await;
            while store.pending_sends() > 1 {
                assert_eq!(fixture.sends(), 1);
                next_turn(&store).await;
            }
            let took = Duration::from_millis((now_ms() - began) as u64);
            assert!(took >= SEND_TEXT_TIMEOUT && took < SEND_TEXT_TIMEOUT + SEND_POLL, "{took:?}");
            assert_eq!(error(&store).as_deref(), Some(SEND_UNCONFIRMED));
            // The next one in the chat is free to go.
            until("the send after it", || store.pending_sends() == 0).await;
            assert_eq!(fixture.mac.lock().sends, ["once", "after"]);

            // Another relaunch leaves it where it is, and only the user sends it again.
            store = relaunched(&fixture, store).await;
            turn(&store).await;
            assert_eq!((fixture.sends(), error(&store).as_deref()), (2, Some(SEND_UNCONFIRMED)));
            let failed = store.state().messages["a"].iter().find(|row| row.error.is_some()).unwrap().guid.clone();
            fixture.mac.lock().working = None;
            store.retry("a", &failed);
            turn(&store).await;
            assert_eq!(fixture.mac.lock().sends, ["once", "after", "once"]);
            assert_eq!((store.pending_sends(), error(&store)), (0, None));
        }

        #[tokio::test(start_paused = true)]
        async fn a_relaunch_does_not_repeat_a_send_whose_answer_was_lost() {
            let fixture = Fixture::new([Fate::AnswerLost]).await;
            let store = fixture.store().await;
            store.send("a", "once", None);
            turn(&store).await;
            let store = relaunched(&fixture, store).await;
            run_out(&store).await;
            assert_eq!((fixture.sends(), error(&store).as_deref()), (1, Some(SEND_UNCONFIRMED)));
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_cut_off_by_a_crash_is_not_repeated() {
            let fixture = Fixture::new([Fate::UnderWay]).await;
            let store = fixture.store().await;
            store.send("a", "once", None);
            // Nothing is written after the request arrives: the note has to be there already.
            until("the request", || fixture.sends() == 1).await;
            let left = std::fs::read(fixture.dir.join("cache/state.json")).unwrap();
            store.inner.stopped.store(true, Ordering::SeqCst);
            turn(&store).await;
            std::fs::write(fixture.dir.join("cache/state.json"), left).unwrap();
            fixture.mac.lock().deliver("once");

            let store = fixture.store().await;
            turn(&store).await;
            assert_eq!((fixture.sends(), store.pending_sends()), (1, 1));
            name_it(&store, "row-0");
            assert_eq!((store.pending_sends(), error(&store)), (0, None));
            assert_eq!(store.state().messages["a"].iter().map(|row| row.guid.as_str()).collect::<Vec<_>>(), ["row-0"]);
        }

        /// The outbox the builds before `SendState` left: nothing in it says what was tried.
        fn from_before(store: &MessagesStore, file: &Path) {
            let mut old: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
            let now = now_ms();
            old["version"] = json!(1);
            old["outbox"] = json!([{
                "chatGuid": "a",
                "tempGuid": "temp-old",
                "optimistic": serde_json::to_value(Message { guid: "temp-old".into(), temp_guid: Some("temp-old".into()), ..message("a", "once", now, true) }).unwrap(),
                "replyRoot": null,
                "send": { "kind": "text", "text": "once", "replyTo": null, "effect": null },
            }]);
            assert_eq!(store.pending_sends(), 0);
            std::fs::write(file, old.to_string()).unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn an_outbox_that_does_not_say_what_was_tried_is_left_to_the_user() {
            let fixture = Fixture::new([]).await;
            let store = fixture.store().await;
            store.inner.schedule_cache();
            store.stop().await;
            from_before(&store, &fixture.dir.join("cache/state.json"));
            let store = fixture.store().await;
            assert_eq!(store.pending_sends(), 1);
            run_out(&store).await;
            assert_eq!((fixture.sends(), error(&store).as_deref()), (0, Some(SEND_UNCONFIRMED)));
        }

        #[tokio::test(start_paused = true)]
        async fn nothing_is_sent_when_the_attempt_cannot_be_written_down() {
            let fixture = Fixture::new([]).await;
            let store = fixture.store().await;
            std::fs::remove_dir_all(fixture.dir.join("cache")).ok();
            std::fs::write(fixture.dir.join("cache"), b"in the way").unwrap();
            store.send("a", "once", None);
            turn(&store).await;
            assert_eq!((fixture.sends(), store.pending_sends()), (0, 0));
            assert!(error(&store).unwrap().starts_with("Not sent"));

            std::fs::remove_file(fixture.dir.join("cache")).unwrap();
            let failed = store.state().messages["a"][0].guid.clone();
            store.retry("a", &failed);
            turn(&store).await;
            assert_eq!((fixture.sends(), store.pending_sends(), error(&store)), (1, 0, None));
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_answered_with_a_redirect_goes_out_once() {
            let fixture = Fixture::new([Fate::Redirected]).await;
            let store = fixture.store().await;
            store.send("a", "once", None);
            run_out(&store).await;
            assert_eq!((fixture.sends(), error(&store).as_deref()), (1, Some(SEND_UNCONFIRMED)));
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_for_a_mac_or_account_that_is_gone_stays_here_although_nobody_said_so() {
            type Change = fn(&mut Mac);
            let changes: [(Change, &str); 4] = [
                (|mac| mac.account = Some("you".into()), MAC_OTHER),
                (|mac| mac.account = Some("nobody".into()), MAC_SILENT),
                (|mac| mac.account = Some(String::new()), MAC_SILENT),
                (|mac| mac.first = Some("another".into()), MAC_OTHER),
            ];
            for (change, why) in changes {
                let fixture = Fixture::new([]).await;
                let store = fixture.store().await;
                store.send("a", "for me", None);
                turn(&store).await;
                change(&mut fixture.mac.lock());
                store.send("a", "still for me", None);
                turn(&store).await;
                assert_eq!(fixture.mac.lock().sends, ["for me"]);
                assert_eq!((store.pending_sends(), error(&store)), (0, Some(format!("Not sent: {why}"))));
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn an_address_that_leads_elsewhere_is_noticed_while_older_connections_stay_open() {
            for deletes in [false, true] {
                let fixture = Fixture::new([]).await;
                let store = fixture.store_with_chat().await;
                // Two reads can be under way at once, and each leaves a connection to use again.
                let filters = SearchFilters::default();
                let _ = tokio::join!(store.reconcile(), store.transport().search_messages("", &filters));
                let opened = fixture.server.requests.lock().iter().map(|request| request.connection).max().unwrap() + 1;
                fixture.mac.lock().moved = Some(opened);
                let error = if deletes {
                    store.delete_chat("a").await;
                    store.state().error.clone()
                } else {
                    store.send("a", "for me", None);
                    until("the verdict", || store.pending_sends() == 0).await;
                    error(&store)
                };
                assert_eq!((fixture.sends(), fixture.deletions()), (0, 0), "deletes: {deletes}");
                assert!(error.is_some_and(|error| error.ends_with(MAC_OTHER)));
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn no_change_of_any_kind_is_asked_of_a_server_that_looks_different() {
            let changes = [
                "a conversation",
                "a schedule",
                "its end",
                "a tapback",
                "an edit",
                "an unsend",
                "a notification",
                "a name",
                "a person",
                "a removal",
                "a goodbye",
                "a receipt",
                "an unread mark",
                "a call",
            ];
            for (change, same) in changes.into_iter().flat_map(|change| [(change, true), (change, false)]) {
                let fixture = Fixture::new([]).await;
                fixture.mac.lock().private_api = true;
                let store = fixture.store().await;
                store.handle(TransportEvent::Chat(Chat { unread: true, ..chat("a", 1000) }));
                store.handle(TransportEvent::Message(Message {
                    guid: "mine".into(),
                    ..message("a", "mine", 1000, true)
                }));
                fixture.mac.lock().account = (!same).then(|| "you".to_owned());
                match change {
                    "a conversation" => assert!(store.create_chat(to_b("hi", &[])).await.is_err()),
                    "a schedule" => {
                        store.schedule_send("a", "later", now_ms() + 60_000).await;
                        assert_eq!(store.state().drafts["a"], "later");
                    }
                    "its end" => store.cancel_scheduled("1").await,
                    "a tapback" => store.react("a", "mine", TapbackKind::Love, ReactOptions::default()).await,
                    "an edit" => store.edit("a", "mine", "else").await,
                    "an unsend" => store.unsend("a", "mine").await,
                    "a notification" => store.notify_silenced("a", "mine").await,
                    "a name" => store.rename_group("a", "us").await,
                    "a person" => store.add_participant("a", "b").await,
                    "a removal" => store.remove_participant("a", "a").await,
                    "a goodbye" => store.leave_group("a").await,
                    "a receipt" => store.mark_read("a").await,
                    "an unread mark" => store.mark_unread("a").await,
                    _ => store.start_facetime("a").await,
                }
                let asked = fixture.server.requests.lock().iter().filter(|request| !request.reads()).count();
                assert_eq!(asked, usize::from(same), "{change}, same server: {same}");
                store.stop().await;
            }
        }

        /// What each request to react asked for.
        fn reactions(fixture: &Fixture) -> Vec<Value> {
            let requests = fixture.server.requests.lock();
            let mut bodies: Vec<Value> = requests
                .iter()
                .filter(|request| request.path() == "/api/v1/message/react")
                .map(Request::json)
                .collect();
            for body in &mut bodies {
                assert_eq!(
                    (body["chatGuid"].take(), body["selectedMessageGuid"].take()),
                    (json!("a"), json!("theirs"))
                );
            }
            bodies
        }

        #[tokio::test(start_paused = true)]
        async fn a_reaction_goes_out_and_comes_back_and_never_does_the_opposite() {
            let fixture = Fixture::new([]).await;
            (fixture.mac.lock().private_api, fixture.mac.lock().api_versions) = (true, vec![1, 2]);
            let store = fixture.store().await;
            assert!(store.state().capabilities.emoji_reactions);
            store.handle(TransportEvent::Chat(chat("a", 1000)));
            store.handle(TransportEvent::Message(Message { guid: "theirs".into(), ..message("a", "hi", 1000, false) }));
            let mine = || {
                store
                    .state()
                    .find_message("a", "theirs")
                    .unwrap()
                    .tapbacks
                    .iter()
                    .map(|item| (item.kind, item.emoji.clone()))
                    .collect::<Vec<_>>()
            };

            let fire = |remove| ReactOptions { emoji: Some("🔥".into()), remove, part_index: None };
            store.react("a", "theirs", TapbackKind::Like, ReactOptions::default()).await;
            assert_eq!(mine(), [(TapbackKind::Like, None)]);
            for _ in 0..2 {
                store.react("a", "theirs", TapbackKind::Emoji, fire(false)).await;
                assert_eq!(mine(), [(TapbackKind::Emoji, Some("🔥".into()))]);
            }
            for _ in 0..2 {
                store.react("a", "theirs", TapbackKind::Emoji, fire(true)).await;
                assert_eq!(mine(), []);
            }

            let blank = |reaction: &str| json!({ "chatGuid": null, "selectedMessageGuid": null, "reaction": reaction });
            let with = |reaction: &str| json!({ "chatGuid": null, "selectedMessageGuid": null, "reaction": reaction, "emoji": "🔥" });
            assert_eq!(reactions(&fixture), [blank("like"), with("emoji"), with("-emoji")]);
            assert_eq!(store.state().error, None);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn an_emoji_an_older_server_refuses_is_not_asked_of_it() {
            let fixture = Fixture::new([]).await;
            fixture.mac.lock().private_api = true;
            let store = fixture.store().await;
            assert!(store.state().capabilities.reactions && !store.state().capabilities.emoji_reactions);
            store.handle(TransportEvent::Chat(chat("a", 1000)));
            store.handle(TransportEvent::Message(Message { guid: "theirs".into(), ..message("a", "hi", 1000, false) }));
            store
                .react(
                    "a",
                    "theirs",
                    TapbackKind::Emoji,
                    ReactOptions { emoji: Some("🔥".into()), ..ReactOptions::default() },
                )
                .await;
            assert!(store.state().find_message("a", "theirs").unwrap().tapbacks.is_empty());
            assert!(reactions(&fixture).is_empty());
            assert!(store.state().reaction_counts.is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn the_receipts_of_one_conversation_are_all_for_the_server_that_was_shown() {
            for same in [true, false] {
                let fixture = Fixture::new([]).await;
                fixture.mac.lock().private_api = true;
                let store = fixture.store().await;
                for guid in ["a", "b"] {
                    store.handle(TransportEvent::Chat(Chat { unread: true, ..chat(guid, 1000) }));
                }
                {
                    let mut state = store.inner.state.write();
                    state.grouping.merged.insert("a".into(), vec!["a".into(), "b".into()]);
                    state.grouping.primary_of = [("a".into(), "a".into()), ("b".into(), "a".into())].into();
                }
                fixture.mac.lock().account = (!same).then(|| "you".to_owned());
                store.mark_read("a").await;
                let asked = fixture.server.requests.lock().iter().filter(|request| !request.reads()).count();
                assert_eq!(asked, if same { 2 } else { 0 }, "same server: {same}");
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn what_may_have_arrived_is_told_from_what_did_not() {
            let fixture = Fixture::new([Fate::AnswerLost]).await;
            let store = fixture.store().await;
            let row = |store: &MessagesStore| {
                store.state().messages["a"]
                    .last()
                    .map(|row| (row.error.clone().unwrap_or_default(), row.unconfirmed))
                    .unwrap()
            };
            store.send("a", "lost", None);
            run_out(&store).await;
            assert_eq!(row(&store), (SEND_UNCONFIRMED.to_owned(), true));
            let store = relaunched(&fixture, store).await;
            assert_eq!(row(&store), (SEND_UNCONFIRMED.to_owned(), true));

            fixture.mac.lock().hangs_up = true;
            let why = |started: Result<(), NotStarted>| started.unwrap_err().why;
            assert_eq!(why(store.create_chat(to_b("hi", &[])).await), SEND_UNCONFIRMED);
            store.schedule_send("a", "later", now_ms() + 60_000).await;
            assert_eq!(store.state().error.as_deref(), Some(SCHEDULE_UNCONFIRMED));
            fixture.mac.lock().hangs_up = false;
            assert_eq!(why(store.create_chat(to_b("hi", &[])).await), "Not sent: Not Found");
            store.schedule_send("a", "later", now_ms() + 60_000).await;
            assert_eq!(store.state().error.as_deref(), Some("Not scheduled: Not Found"));

            fixture.mac.lock().account = Some("you".into());
            store.send("a", "for me", None);
            turn(&store).await;
            assert_eq!(row(&store), (format!("Not sent: {MAC_OTHER}"), false));

            fixture.mac.lock().account = None;
            store.handle(TransportEvent::Server(store.transport().server_info().await.unwrap()));
            let lost = store.state().messages["a"].iter().find(|row| row.unconfirmed).unwrap().guid.clone();
            store.retry("a", &lost);
            assert!(!store.state().messages["a"].iter().any(|row| row.unconfirmed));
            turn(&store).await;
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_written_for_a_mac_that_named_no_account_is_not_sent() {
            let fixture = Fixture::new([]).await;
            fixture.mac.lock().account = Some("nobody".into());
            let store = fixture.store().await;
            store.send("a", "whose", None);
            turn(&store).await;
            assert_eq!(
                (fixture.sends(), store.pending_sends(), error(&store)),
                (0, 0, Some(format!("Not sent: {MAC_UNKNOWN}")))
            );
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_mac_without_an_icloud_account_goes_by_its_imessage_one() {
            let fixture = Fixture::new([]).await;
            (fixture.mac.lock().account, fixture.mac.lock().imessage) = (Some("nobody".into()), Some("me".into()));
            let store = fixture.store().await;
            store.send("a", "for me", None);
            turn(&store).await;
            for (imessage, why) in [(Some("you".into()), MAC_OTHER), (None, MAC_SILENT)] {
                fixture.mac.lock().imessage = Some("me".into());
                store.handle(TransportEvent::Server(store.transport().server_info().await.unwrap()));
                fixture.mac.lock().imessage = imessage;
                store.send("a", "still for me", None);
                turn(&store).await;
                let last = store.state().messages["a"].last().unwrap().error.clone();
                assert_eq!((store.pending_sends(), last), (0, Some(format!("Not sent: {why}"))));
            }
            assert_eq!(fixture.mac.lock().sends, ["for me"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_new_address_password_version_host_name_or_agent_fails_nothing() {
            let fixture = Fixture::new([]).await;
            let store = fixture.store().await;
            store.handle(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None });
            store.send("a", "for this mac", None);
            store.stop().await;

            fixture.mac.lock().host = Some("me@mac.office".into());
            let options = BlueBubblesOptions {
                url: fixture.server.url.replace("127.0.0.1", "localhost"),
                password: "another".into(),
                attachments_dir: fixture.dir.join("attachments"),
            };
            let transport = Arc::new(BlueBubblesTransport::new(options, reqwest::Client::new()));
            let cache = Some(Arc::new(StateCache::new(&fixture.dir.join("cache"))));
            let agent = Some(AgentConfig { url: "http://127.0.0.1:1".into(), token: "next".into() });
            let store = MessagesStore::new(
                transport,
                StoreOptions { cache, agent, ..super::options() },
                tokio::runtime::Handle::current(),
            );
            store.restore().await;
            store.handle(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
            until("the send", || store.pending_sends() == 0).await;
            assert_eq!((fixture.mac.lock().sends.clone(), error(&store)), (vec!["for this mac".to_owned()], None));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn what_is_written_retried_or_deleted_offline_is_on_disk_at_once() {
            let fixture = Fixture::new([]).await;
            let store = fixture.offline_store();
            store.restore().await;
            let began = tokio::time::Instant::now();
            store.send("a", "one", None);
            until("the first one", || fixture.on_disk() == ["one"]).await;
            store.send("a", "two", None);
            until("the second one", || fixture.on_disk() == ["one", "two"]).await;

            let first = store.inner.private.lock().outbox[0].clone();
            store.conclude(&first, SendState::Failed { error: "no".into(), attempted: false });
            store.retry("a", &first.temp_guid);
            until("the one tried again", || fixture.on_disk() == ["two", "one"]).await;

            let second = store.inner.private.lock().outbox[0].clone();
            store.conclude(&second, SendState::Failed { error: "no".into(), attempted: false });
            store.discard("a", &second.temp_guid);
            until("the deletion", || fixture.on_disk() == ["one"]).await;
            assert_eq!(began.elapsed(), Duration::ZERO);
        }

        #[tokio::test(start_paused = true)]
        async fn a_deletion_the_disk_refuses_leaves_the_message_in_sight() {
            for refuses in [true, false] {
                let fixture = Fixture::new([]).await;
                let store = fixture.offline_store();
                store.restore().await;
                store.inner.private.lock().account = Some("me".into());
                store.inner.state.write().cursor = Some(RowCursor { row: 1, guid: Some("first".into()) });
                store.send("a", "once", None);
                until("the disk", || fixture.on_disk() == ["once"]).await;
                // The disk goes on to say that it has yet to be sent.
                let (cache, aside) = (fixture.dir.join("cache"), fixture.dir.join("aside"));
                std::fs::rename(&cache, &aside).unwrap();
                std::fs::write(&cache, b"in the way").unwrap();
                store.handle(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
                until("the verdict", || store.pending_sends() == 0).await;
                store.handle(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None });
                assert_eq!(fixture.sends(), 0);
                let put_back = || {
                    std::fs::remove_file(&cache).unwrap();
                    std::fs::rename(&aside, &cache).unwrap();
                };
                if !refuses {
                    let _writing = store.inner.options.cache.as_ref().unwrap().hold().await;
                    put_back();
                }
                let failed = store.state().messages["a"][0].guid.clone();
                store.discard("a", &failed);
                until("the end", || store.state().messages["a"].is_empty() || store.state().error.is_some()).await;
                assert_eq!(store.state().messages["a"].len(), usize::from(refuses));
                assert_eq!(store.state().error.as_ref().is_some_and(|error| error.starts_with("Not deleted")), refuses);
                store.stop().await;
                drop(store);
                if refuses {
                    put_back();
                }
                let store = fixture.store().await;
                until("the outbox to rest", || store.pending_sends() == 0).await;
                assert_eq!(fixture.sends(), usize::from(refuses));
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_named_on_the_socket_is_off_the_disk_at_once() {
            let fixture = Fixture::new([Fate::AnswerLost]).await;
            let store = fixture.store().await;
            store.send("a", "once", None);
            turn(&store).await;
            assert_eq!(fixture.on_disk(), ["once"]);
            let began = tokio::time::Instant::now();
            name_it(&store, "row-0");
            until("the disk", || fixture.on_disk().is_empty()).await;
            assert_eq!(began.elapsed(), Duration::ZERO);
        }

        #[tokio::test(start_paused = true)]
        async fn a_message_the_disk_refuses_is_not_left_to_look_queued() {
            let fixture = Fixture::new([]).await;
            let store = fixture.offline_store();
            store.restore().await;
            std::fs::write(fixture.dir.join("cache"), b"in the way").unwrap();
            store.send("a", "once", None);
            until("the verdict", || store.pending_sends() == 0).await;
            assert!(error(&store).unwrap().starts_with("Not sent"));
        }

        #[tokio::test(start_paused = true)]
        async fn what_waits_to_be_sent_outlives_the_rest_of_a_damaged_file() {
            for damage in ["chats", "version"] {
                let fixture = Fixture::new([Fate::AnswerLost]).await;
                let store = fixture.store().await;
                store.send("a", "left", None);
                turn(&store).await;
                store.handle(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None });
                store.send("a", "waiting", None);
                store.stop().await;
                let file = fixture.dir.join("cache/state.json");
                let mut state: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
                state[damage] = json!(9);
                std::fs::write(&file, state.to_string()).unwrap();

                let store = fixture.offline_store();
                store.restore().await;
                let states: Vec<bool> = store
                    .inner
                    .private
                    .lock()
                    .outbox
                    .iter()
                    .map(|item| matches!(item.state, SendState::Attempted { .. }))
                    .collect();
                assert_eq!((states, store.pending_sends()), (vec![true, false], 2), "{damage}");
                assert!(store.state().error.is_none());
                until("the disk", || fixture.on_disk() == ["left", "waiting"]).await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_recovery_cut_short_at_any_step_leaves_the_next_launch_every_send() {
            let fixture = Fixture::new([Fate::AnswerLost]).await;
            let store = fixture.store().await;
            store.send("a", "left", None);
            turn(&store).await;
            store.handle(TransportEvent::Connection { status: ConnectionStatus::Offline, error: None });
            store.send("a", "waiting", None);
            store.stop().await;
            let cache = fixture.dir.join("cache");
            let mut state: Value = serde_json::from_slice(&std::fs::read(cache.join("state.json")).unwrap()).unwrap();
            state["chats"] = json!(9);
            std::fs::write(cache.join("state.json"), state.to_string()).unwrap();

            let recover = async || {
                let store = fixture.offline_store();
                store.restore().await;
                let outbox: Vec<(String, bool)> = store
                    .inner
                    .private
                    .lock()
                    .outbox
                    .iter()
                    .map(|item| (item.optimistic.text.clone(), item.state == SendState::Queued))
                    .collect();
                assert_eq!(outbox, [("left".to_owned(), false), ("waiting".to_owned(), true)]);
                assert!(store.state().chat("a").is_some());
                store.stop().await;
            };
            crate::cache::crashes::watch(&cache);
            recover().await;
            let crashes = crate::cache::crashes::taken(&cache);
            assert!(crashes.len() >= 5);
            for left in crashes {
                left.put_back(&cache);
                recover().await;
                assert_eq!(fixture.on_disk(), ["left", "waiting"]);
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_file_nobody_can_read_is_not_passed_over_in_silence() {
            let fixture = Fixture::new([]).await;
            let store = fixture.store().await;
            store.stop().await;
            std::fs::write(fixture.dir.join("cache/state.json"), b"\0\0\0").unwrap();
            let store = fixture.store().await;
            assert_eq!(store.state().error.as_deref(), Some(CACHE_UNREADABLE));
            store.send("a", "goes on", None);
            turn(&store).await;
            assert_eq!(fixture.mac.lock().sends, ["goes on"]);
        }

        #[tokio::test(start_paused = true)]
        async fn what_is_written_before_the_cache_is_read_joins_what_was_in_it() {
            for stopped in [false, true] {
                let fixture = Fixture::new([]).await;
                let before = fixture.offline_store();
                before.restore().await;
                before.send("a", "from before", None);
                before.stop().await;

                let store = fixture.offline_store();
                store.send("a", "early", None);
                if stopped {
                    store.stop().await
                } else {
                    assert!(store.restore().await)
                }
                assert_eq!(fixture.on_disk(), ["from before", "early"]);
                assert_eq!(
                    store.state().messages["a"].iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
                    ["from before", "early"]
                );
            }
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_on_disk_runs_out_of_time_when_the_launch_after_it_finds_no_server() {
            let fixture = Fixture::new([Fate::AnswerLost]).await;
            let store = fixture.store().await;
            store.send("a", "once", None);
            turn(&store).await;
            store.stop().await;
            let store = fixture.offline_store();
            store.restore().await;
            run_out(&store).await;
            assert_eq!((fixture.sends(), error(&store).as_deref()), (1, Some(SEND_UNCONFIRMED)));
            until("the disk", || {
                std::fs::read_to_string(fixture.dir.join("cache/state.json")).unwrap().contains("unconfirmed")
            })
            .await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_file_is_all_read_before_the_send_begins() {
            let fixture = Fixture::new([]).await;
            let file = fixture.dir.join("clip.mov");
            std::fs::write(&file, b"frames").unwrap();
            let store = fixture.store().await;
            fixture.mac.lock().cuts = Some(file.clone());
            store.send_attachment("a", &file, None);
            turn(&store).await;
            let uploads = fixture.mac.lock().uploads.clone();
            assert_eq!((uploads.len(), store.pending_sends(), error(&store)), (1, 0, None));
            assert_eq!(std::fs::read(&file).unwrap(), b"cut");
            assert!(uploads[0].windows(6).any(|part| part == b"frames"));
            store.stop().await;
        }

        #[cfg(unix)]
        #[tokio::test(start_paused = true)]
        async fn a_file_that_hangs_halfway_holds_up_no_other_chat_and_fails() {
            let fixture = Fixture::new([]).await;
            let file = fixture.dir.join("clip.mov");
            assert!(std::process::Command::new("mkfifo").arg(&file).status().unwrap().success());
            let mut writer = std::fs::OpenOptions::new().read(true).write(true).open(&file).unwrap();
            std::io::Write::write_all(&mut writer, b"fra").unwrap();
            let store = fixture.store().await;
            store.send_attachment("a", &file, None);
            store.send("a", "after it", None);
            store.send("b", "elsewhere", None);
            until("the other chat", || store.pending_sends() == 2).await;
            assert_eq!((fixture.mac.lock().sends.clone(), error(&store)), (vec!["elsewhere".to_owned()], None));
            tokio::time::advance(PREPARE_LIMIT).await;
            until("the rest of the chat", || store.pending_sends() == 0).await;
            assert_eq!(fixture.mac.lock().sends, ["elsewhere", "after it"]);
            assert_eq!(error(&store), Some(format!("Not sent: {FILE_SLOW}")));
            // Lets the read end, which the runtime waits for.
            drop(writer);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_file_that_is_gone_or_too_large_fails_and_holds_up_nothing() {
            for (name, why) in [("gone.mov", "No such file"), ("huge.mov", "larger than 250 MB")] {
                let fixture = Fixture::new([]).await;
                let file = fixture.dir.join(name);
                if name == "huge.mov" {
                    std::fs::File::create(&file).unwrap().set_len(crate::transport::UPLOAD_LIMIT + 1).unwrap();
                }
                let store = fixture.store().await;
                store.send_attachment("a", &file, None);
                store.send("a", "after it", None);
                until("the rest of the chat", || store.pending_sends() == 0).await;
                assert_eq!(fixture.mac.lock().sends, ["after it"]);
                assert!(
                    error(&store).is_some_and(|error| error.starts_with("Not sent") && error.contains(why)),
                    "{:?}",
                    error(&store)
                );
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn leaves_a_slow_upload_to_the_server_and_lets_other_chats_go_on() {
            let fixture = Fixture::new([Fate::UnderWay]).await;
            let file = fixture.dir.join("clip.mov");
            std::fs::write(&file, b"frames").unwrap();
            let store = fixture.store().await;
            store.send_attachment("a", &file, None);
            turn(&store).await;
            store.send("b", "meanwhile", None);
            until("the other chat", || store.pending_sends() == 1).await;
            // Eighteen minutes.
            for _ in 0..108 {
                next_turn(&store).await;
            }
            assert_eq!((fixture.sends(), store.pending_sends(), error(&store)), (2, 1, None));

            let store = relaunched(&fixture, store).await;
            run_out(&store).await;
            assert_eq!((fixture.sends(), error(&store).as_deref()), (2, Some(SEND_UNCONFIRMED)));
        }
    }

    mod reading {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn pages_the_chats_it_has_not_opened_in_the_background() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for index in 0..60 {
                transport.lock().messages.push(message("b", &format!("older {index}"), index + 1, false));
            }
            let store = started(&transport, options()).await;
            settle(&store).await;
            assert_eq!(store.state().selected_chat.as_deref(), Some("a"));
            assert_eq!(store.state().messages["b"].len(), 50);
            assert!(matches!(store.state().reach.get("b"), Some(Reach::From(_))));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn downloads_the_media_of_recent_messages_in_the_background() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            transport.lock().messages.extend([
                media("b", "att-photo", 900, 1024, "image/jpeg"),
                media("b", "att-video", 910, 30 * 1024 * 1024, "video/quicktime"),
                media("b", "att-voice", 920, 20_000, "audio/mp4"),
                // Too big for its kind, and a file that is not media at all: both wait to be asked for.
                media("b", "att-huge", 930, 40 * 1024 * 1024, "image/jpeg"),
                media("b", "att-doc", 940, 1024, "application/pdf"),
            ]);
            let store = started(&transport, options()).await;
            tokio::time::sleep(Duration::from_millis(5000)).await;
            assert_eq!(transport.lock().attachment_calls, ["att-photo", "att-video", "att-voice"]);
            assert_eq!(
                store.state().messages["b"][0].attachments[0].local_path,
                Some(PathBuf::from("/cache/att-photo.jpg"))
            );
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn pages_a_chat_the_socket_touched_before_it_was_opened() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for index in 0..60 {
                transport.lock().messages.push(message("b", &format!("older {index}"), index + 1, false));
            }
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            assert_eq!(store.state().selected_chat.as_deref(), Some("a"));
            let fresh = message("b", "just arrived", 5000, false);
            transport.lock().messages.push(fresh.clone());
            transport.emit(TransportEvent::Message(fresh));
            settle(&store).await;
            assert_eq!(store.state().messages["b"].len(), 1);

            store.select_chat(Some("b")).await;
            assert_eq!(store.state().messages["b"].len(), 50);
            assert_eq!(store.state().messages["b"][49].text, "just arrived");
            assert!(matches!(store.state().reach.get("b"), Some(Reach::From(_))));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn keeps_chat_and_message_identity_when_a_reconcile_brings_back_the_same_data() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            for index in 0..5 {
                transport.lock().messages.push(message("a", &format!("row {index}"), index + 1, false));
            }
            let store = started(&transport, options()).await;
            store.engage("a");
            settle(&store).await;
            let chats_before = store.state().chats.clone();
            let rows_before = store.state().messages["a"].clone();
            let mut events = store.events();
            store.reconcile().await;
            settle(&store).await;
            {
                let state = store.state();
                assert!(chats_before.iter().zip(&state.chats).all(|(a, b)| Arc::ptr_eq(a, b)));
                assert!(rows_before.iter().zip(&state.messages["a"]).all(|(a, b)| Arc::ptr_eq(a, b)));
                let repaints: Vec<StoreEvent> = drain(&mut events)
                    .into_iter()
                    .filter(|event| {
                        matches!(
                            event,
                            StoreEvent::ChatList
                                | StoreEvent::Chat(_)
                                | StoreEvent::Thread(_)
                                | StoreEvent::Message { .. }
                        )
                    })
                    .collect();
                assert_eq!(repaints, []);
            }
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn applies_a_page_as_one_publish_rather_than_one_per_row() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for index in 0..50 {
                transport.lock().messages.push(message("b", &format!("row {index}"), index + 1, false));
            }
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            let mut events = store.events();
            store.select_chat(Some("b")).await;
            assert_eq!(store.state().messages["b"].len(), 50);
            assert!(drain(&mut events).len() < 10);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn trims_a_conversation_once_it_is_not_the_open_one_leaving_it_pageable() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for index in 0..260 {
                transport.lock().messages.push(message("b", &format!("row {index}"), index + 1, false));
            }
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.select_chat(Some("b")).await;
            store.load_earlier("b").await;
            store.load_earlier("b").await;
            store.load_earlier("b").await;
            // What the open thread paged is what the reader is looking at, so it stays.
            // Two rows of each page are of the moment the one before it ended at.
            assert_eq!(store.state().messages["b"].len(), 194);

            store.select_chat(Some("a")).await;
            assert_eq!(store.state().messages["b"].len(), 100);
            assert_eq!(store.state().messages["b"][99].text, "row 259");
            assert!(matches!(store.state().reach.get("b"), Some(Reach::From(_))));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn catches_up_in_pages_of_ten() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            let base = store.state().last_sync_at;
            for index in 0..25 {
                transport.lock().messages.push(message("a", &format!("missed {index}"), base + index + 1, false));
            }
            tokio::time::sleep(Duration::from_millis(30)).await;

            store.reconcile().await;
            assert_eq!(transport.lock().row_calls, [10, 10, 10]);
            assert_eq!(texts(&store, "a").iter().filter(|text| text.starts_with("missed")).count(), 25);
            assert!(store.state().last_sync_at > base + 25);
            store.stop().await;
        }

        /// Pages every chat in the list, so a pass finds nothing left to page.
        async fn paged(transport: &Arc<FakeTransport>) -> MessagesStore {
            let store = started(transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            let guids: Vec<String> = store.state().chats.iter().map(|chat| chat.guid.clone()).collect();
            for guid in guids {
                store.load_older(&guid, true).await;
            }
            store
        }

        #[tokio::test(start_paused = true)]
        async fn finds_messages_icloud_stored_long_after_their_own_date() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            transport.lock().messages.push(message("b", "newest", 9000, false));
            let store = paged(&transport).await;
            // "a" was empty when it was paged, which is what a Mac still syncing looks like.
            assert_eq!(texts(&store, "a"), [""; 0]);
            transport
                .lock()
                .messages
                .extend([message("a", "last month", 500, false), message("b", "in between", 4000, true)]);
            store.reconcile().await;
            assert_eq!(texts(&store, "a"), ["last month"]);
            assert_eq!(texts(&store, "b"), ["in between", "newest"]);
            assert_eq!(store.state().chat("b").unwrap().last_message.as_ref().unwrap().text, "newest");
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn leaves_a_row_older_than_the_loaded_ones_to_paging() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for index in 0..60 {
                transport.lock().messages.push(message("b", &format!("row {index}"), 1000 + index, false));
            }
            let store = paged(&transport).await;
            let ancient = message("b", "ancient", 1, false);
            transport.lock().messages.push(ancient.clone());
            transport.emit(TransportEvent::Message(ancient));
            settle(&store).await;
            store.reconcile().await;
            assert_eq!(texts(&store, "b")[0], "row 10");
            store.load_older("b", true).await;
            assert_eq!(texts(&store, "b")[..2], ["ancient", "row 0"]);
            assert_eq!(store.state().reach.get("b"), Some(&Reach::Whole));
            store.stop().await;
        }

        /// A store with "b" of sixty rows never paged, and its first page asked for but not here yet.
        async fn paging(transport: &Arc<FakeTransport>) -> (MessagesStore, tokio::task::JoinHandle<()>) {
            for index in 0..60 {
                transport.lock().messages.push(message("b", &format!("row {index}"), 1000 + index, false));
            }
            let store = started(transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            transport.lock().page_delay_ms = 1000;
            let running = store.clone();
            let page = tokio::spawn(async move { running.load_older("b", true).await });
            settle(&store).await;
            transport.lock().page_delay_ms = 0;
            (store, page)
        }

        #[tokio::test(start_paused = true)]
        async fn a_send_from_long_ago_does_not_hide_what_came_between() {
            let dir =
                std::env::temp_dir().join(format!("messages-store-floor-{}-{}", std::process::id(), fastrand::u64(..)));
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let first = started(
                &transport,
                StoreOptions { cache: Some(Arc::new(StateCache::new(&dir))), warm_chats: Some(0), ..options() },
            )
            .await;
            transport.lock().send_failures = VecDeque::from([Failure::Server]);
            first.send("a", "refused", None);
            settle(&first).await;
            first.stop().await;
            for index in 0..120 {
                transport.lock().messages.push(message("a", &format!("row {index}"), now_ms() + 1000 + index, false));
            }

            let store = started(
                &transport,
                StoreOptions { cache: Some(Arc::new(StateCache::new(&dir))), warm_chats: Some(0), ..options() },
            )
            .await;
            assert_eq!(texts(&store, "a")[..2], ["refused", "row 70"]);
            store.load_older("a", true).await;
            store.load_older("a", true).await;
            assert_eq!(texts(&store, "a").len(), 121);
            assert_eq!(store.state().reach.get("a"), Some(&Reach::Whole));
            store.stop().await;
            std::fs::remove_dir_all(&dir).ok();
        }

        /// What the server has is in the thread or the thread counts as never paged,
        /// whichever of the page, the sweep and a reset gets the lock first.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_page_and_the_sweep_hand_over_without_dropping_a_message() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store =
                store_with(&transport, StoreOptions { warm_chats: Some(0), page_size: Some(1000), ..options() });
            for round in 0..400 {
                store.inner.update(|state, _| {
                    state.reach.clear();
                    state.messages.clear();
                });
                transport.lock().messages =
                    (0..10).map(|index| message("b", &format!("row {index}"), 1000 + index, false)).collect();
                let barrier = Arc::new(tokio::sync::Barrier::new(2));
                let (paging, start) = (store.clone(), barrier.clone());
                let page = tokio::spawn(async move {
                    start.wait().await;
                    paging.load_older("b", true).await;
                });
                let (sweeping, server) = (store.clone(), transport.clone());
                let sweep = tokio::spawn(async move {
                    barrier.wait().await;
                    for index in 0..60 {
                        let new = message("b", &format!("new {index}"), 5000 + index, false);
                        server.lock().messages.push(new.clone());
                        if round % 2 == 0 {
                            sweeping.apply_swept(vec![new], Arrival::CatchUp)
                        } else {
                            sweeping.repage_all()
                        }
                    }
                });
                page.await.unwrap();
                sweep.await.unwrap();
                if store.state().reach.contains_key("b") {
                    assert_eq!(texts(&store, "b").len(), 70, "round {round}");
                }
            }
        }

        /// With `private` taken, each stops between looking at the thread and changing it.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn neither_a_page_nor_the_sweep_lets_go_of_the_thread_halfway() {
            let transport = FakeTransport::new(vec![chat("b", 1000)]);
            let store = store_with(&transport, options());
            let request = PageRequest::new(&store, "b");
            let halfway = |run: &(dyn Fn() + Sync)| {
                std::thread::scope(|scope| {
                    let private = store.inner.private.lock();
                    let running = scope.spawn(run);
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    let mut held = false;
                    while !held && std::time::Instant::now() < deadline {
                        held = store.inner.state.try_write_for(Duration::from_millis(100)).is_none();
                    }
                    drop(private);
                    running.join().unwrap();
                    held
                })
            };
            assert!(halfway(&|| store.apply_swept(vec![message("b", "swept", 5000, false)], Arrival::CatchUp)));
            assert!(halfway(&|| assert!(
                request.commit(0, vec![message("b", "paged", 1000, false)], None, |_| Reach::From(1000))
            )));
            assert_eq!(texts(&store, "b"), ["paged", "swept"]);
        }

        #[tokio::test]
        async fn what_the_stream_told_outlasts_every_page_from_before_it() {
            let link = petrel_proto::Pairing { address: "127.0.0.1:1".into(), token: "t".into(), fingerprint: [0; 32] }
                .to_string();
            let server = crate::petrel::Server::new(&link, "").unwrap();
            let options = crate::petrel::PetrelOptions { server, attachments_dir: crate::testing::temp_dir("told") };
            let store = MessagesStore::new(
                Arc::new(crate::petrel::PetrelTransport::new(options).unwrap()),
                StoreOptions::default(),
                tokio::runtime::Handle::current(),
            );
            let row = |guid: &str, text: &str, date| Message { guid: guid.into(), ..message("b", text, date, false) };
            let page = || vec![row("edited", "before", 1000), row("removed", "gone", 1001)];
            let pages = [PageRequest::new(&store, "b"), PageRequest::new(&store, "b")];
            store.handle(TransportEvent::MessageChanged(row("edited", "after", 1000)));
            store.handle(TransportEvent::MessageRemoved { guid: "removed".into() });
            for request in &pages {
                assert!(request.commit(0, page(), None, |_| Reach::From(1000)));
                assert_eq!(texts(&store, "b"), ["after"]);
            }

            // One in front of the thread waits for the page that reaches it.
            let older = [PageRequest::new(&store, "b"), PageRequest::new(&store, "b")];
            store.handle(TransportEvent::MessageChanged(row("old", "after too", 500)));
            assert_eq!(texts(&store, "b"), ["after"]);
            for request in &older {
                let reach = store.state().reach["b"];
                assert!(request.commit(
                    0,
                    vec![row("old", "before", 500)],
                    matches!(reach, Reach::From(1000)).then_some(1000),
                    |_| Reach::From(500)
                ));
                assert_eq!(texts(&store, "b"), ["after too", "after"]);
            }

            // A page asked for since has what was told, and what came after that.
            let since = PageRequest::new(&store, "b");
            let [mut again, _] = pages;
            again.renew();
            drop(older);
            assert!(again.commit(0, vec![row("edited", "asked again", 1000)], None, |_| Reach::From(500)));
            assert_eq!(texts(&store, "b"), ["after too", "asked again"]);
            assert!(since.commit(0, vec![row("edited", "after that", 1000)], None, |_| Reach::From(500)));
            assert_eq!(texts(&store, "b"), ["after too", "after that"]);
        }

        #[tokio::test(start_paused = true)]
        async fn an_ancient_message_during_the_first_page_leaves_no_gap_behind_it() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let (store, page) = paging(&transport).await;
            let ancient = message("b", "ancient", 1, false);
            transport.lock().messages.push(ancient.clone());
            transport.emit(TransportEvent::Message(ancient));
            page.await.unwrap();
            assert_eq!(texts(&store, "b")[0], "row 10");
            store.load_older("b", true).await;
            assert_eq!(texts(&store, "b").len(), 61);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_message_the_sweep_finds_during_the_first_page_is_kept() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let (store, page) = paging(&transport).await;
            transport
                .lock()
                .messages
                .extend([message("b", "just now", now_ms(), false), message("b", "ancient", 1, false)]);
            store.reconcile().await;
            assert_eq!(store.state().cursor.as_ref().unwrap().row, 62);
            page.await.unwrap();
            assert_eq!(texts(&store, "b").last().unwrap(), "just now");
            assert_eq!(texts(&store, "b")[0], "row 10");
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_page_from_before_the_threads_were_reset_is_asked_for_again() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let (store, page) = paging(&transport).await;
            for index in 0..REPAGE_ROWS as i64 + 1 {
                transport.lock().messages.push(message("a", "flood", 5000 + index, false));
            }
            transport.lock().messages.push(message("b", "just now", now_ms(), false));
            store.reconcile().await;
            page.await.unwrap();
            assert_eq!(texts(&store, "b").last().unwrap(), "just now");
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn pages_the_threads_again_when_more_changed_than_a_sweep_walks() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for index in 0..REPAGE_ROWS as i64 {
                transport.lock().messages.push(message("a", "flood", 1000 + index, true));
            }
            transport.lock().messages.push(message("b", "seen?", 5000, true));
            let store = paged(&transport).await;
            transport.lock().messages.iter_mut().for_each(|item| item.date_read = Some(now_ms()));
            store.reconcile().await;
            store.select_chat(Some("b")).await;
            assert!(store.state().messages["b"][0].date_read.is_some());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_burst_of_changes_resets_the_threads_once() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for index in 0..REPAGE_ROWS as i64 * 2 {
                transport.lock().messages.push(message("a", "flood", 1000 + index, true));
            }
            transport.lock().messages.push(message("b", "seen?", 5000, true));
            let store = paged(&transport).await;
            transport.lock().messages.iter_mut().for_each(|item| item.date_read = Some(now_ms()));
            // Someone's phone lives in next week.
            transport.lock().messages.last_mut().unwrap().date_read = Some(now_ms() + 7 * 24 * 3_600_000);
            tokio::time::advance(Duration::from_secs(1)).await;
            store.reconcile().await;
            assert_eq!(store.inner.private.lock().paging_epoch, 2);
            for guid in ["a", "b"] {
                store.load_older(guid, true).await;
            }
            transport.lock().change_calls = 0;
            for pass in 1..4 {
                tokio::time::advance(Duration::from_secs(30)).await;
                store.reconcile().await;
                assert_eq!(transport.lock().change_calls, pass);
            }
            assert_eq!(store.inner.private.lock().paging_epoch, 2);
            assert!(store.state().reach.contains_key("b"));

            // What changes after it is still picked up.
            transport.lock().messages[REPAGE_ROWS as usize * 2 - 1].date_edited = Some(now_ms());
            transport.lock().messages[REPAGE_ROWS as usize * 2 - 1].text = "edited".into();
            tokio::time::advance(Duration::from_secs(30)).await;
            store.reconcile().await;
            assert_eq!(texts(&store, "a").last().unwrap(), "edited");
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_burst_dated_in_the_future_resets_the_threads_once() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for index in 0..REPAGE_ROWS as i64 + 1 {
                transport.lock().messages.push(message("a", "flood", 1000 + index, true));
            }
            transport.lock().messages.push(message("b", "seen?", 5000, true));
            let store = paged(&transport).await;
            let next_week = now_ms() + 7 * 24 * 3_600_000;
            transport
                .lock()
                .messages
                .iter_mut()
                .filter(|item| item.chat_guid == "a")
                .for_each(|item| item.date_read = Some(next_week));
            store.reconcile().await;
            assert_eq!(store.inner.private.lock().paging_epoch, 2);
            transport.lock().change_calls = 0;
            for pass in 1..4 {
                tokio::time::advance(Duration::from_secs(30)).await;
                store.reconcile().await;
                assert_eq!(transport.lock().change_calls, pass);
            }
            assert_eq!(store.inner.private.lock().paging_epoch, 2);

            // What happens today is still picked up, and next week's comes next week.
            store.load_older("b", true).await;
            transport.lock().messages.last_mut().unwrap().date_read = Some(now_ms());
            tokio::time::advance(Duration::from_secs(30)).await;
            store.reconcile().await;
            assert!(store.state().messages["b"][0].date_read.is_some());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_dropped_connection_costs_only_the_batch_that_was_asked_for_its_turn() {
            let transport = FakeTransport::new(vec![chat("a", 2000)]);
            transport.lock().messages.extend(
                (0..50).map(|index| Message { attachment_pending: true, ..message("a", "", 1000 + index, false) }),
            );
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            settle(&store).await;
            transport.lock().guid_calls.clear();
            store.inner.private.lock().pending_asked.clear();
            transport.lock().guids_dropped = 1;
            store.refresh_pending().await;
            store.refresh_pending().await;
            let calls = transport.lock().guid_calls.clone();
            assert_eq!(calls.iter().map(Vec::len).collect::<Vec<_>>(), [PENDING_BATCH; 2]);
            assert!(calls[0].iter().all(|guid| !calls[1].contains(guid)));
            assert!(store.inner.private.lock().pending_asked.values().all(|(misses, _)| *misses == 1));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn an_older_page_that_lands_after_the_thread_was_trimmed_leaves_no_gap() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            transport
                .lock()
                .messages
                .extend((0..300).map(|index| message("a", &format!("row {index}"), 1000 + index, false)));
            transport.lock().messages.push(message("b", "elsewhere", 1, false));
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            for _ in 0..3 {
                store.load_older("a", true).await;
            }
            assert!(texts(&store, "a").len() > KEEP_MESSAGES);
            transport.lock().page_delay_ms = 1000;
            tokio::join!(store.load_older("a", true), async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                store.select_chat(Some("b")).await;
            });
            transport.lock().page_delay_ms = 0;
            let here = texts(&store, "a");
            assert_eq!((here.len(), here[0].as_str()), (KEEP_MESSAGES, "row 200"));
            while store.state().reach["a"] != Reach::Whole {
                store.load_older("a", true).await;
            }
            assert_eq!(texts(&store, "a"), (0..300).map(|index| format!("row {index}")).collect::<Vec<_>>());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn an_attachment_that_arrives_after_its_message_is_found_wherever_that_is_loaded() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            for guid in ["a", "b"] {
                transport.lock().messages.extend((0..130).map(|index| Message {
                    attachment_pending: index < 120,
                    ..message(guid, "", 1000 + index, false)
                }));
            }
            let store = paged(&transport).await;
            store.load_older("a", true).await;
            store.load_older("a", true).await;
            store.reconcile().await;
            assert!(store.state().messages["a"][0].attachment_pending);
            for item in transport.lock().messages.iter_mut().filter(|item| item.attachment_pending) {
                item.attachment_pending = false;
                item.attachments =
                    media(&item.chat_guid, &format!("att-{}", item.guid), 1, 10, "image/jpeg").attachments;
            }
            for _ in 0..2 {
                tokio::time::advance(PENDING_WAIT * 2).await;
                store.reconcile().await;
            }
            {
                let state = store.state();
                assert_eq!(state.messages["a"].len(), 130);
                assert!(state.messages.values().flatten().all(|item| !item.attachment_pending));
                assert_eq!(
                    state.messages["a"]
                        .iter()
                        .chain(&state.messages["b"])
                        .filter(|item| item.attachments.len() == 1)
                        .count(),
                    120 + 40
                );
            }
            transport.lock().guid_calls.clear();
            store.reconcile().await;
            assert!(transport.lock().guid_calls.is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn attachments_that_stay_away_cost_a_pass_little_and_every_message_gets_its_turn() {
            let mut chats = vec![chat("open", 100_000)];
            chats.extend((0..30).map(|index| chat(&format!("c{index}"), 1000 + index)));
            let transport = FakeTransport::new(chats);
            for guid in ["open".to_owned()].into_iter().chain((0..30).map(|index| format!("c{index}"))) {
                transport.lock().messages.extend(
                    (0..50)
                        .map(|index| Message { attachment_pending: true, ..message(&guid, "", 1000 + index, false) }),
                );
            }
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            settle(&store).await;
            for index in 0..30 {
                store.load_older(&format!("c{index}"), true).await;
            }
            let of_open: HashSet<String> = store.state().messages["open"].iter().map(|row| row.guid.clone()).collect();
            tokio::time::advance(PENDING_WAIT * 2).await;
            transport.lock().guid_calls.clear();
            // Nothing the server has to say about this one, in any batch.
            transport.lock().poison = of_open.iter().next().cloned();

            store.reconcile().await;
            let first: Vec<Vec<String>> = std::mem::take(&mut transport.lock().guid_calls);
            assert_eq!(first.iter().map(Vec::len).collect::<Vec<_>>(), [25; 4]);
            assert_eq!(first[..2].iter().flatten().cloned().collect::<HashSet<_>>(), of_open);

            // Half an hour of passes.
            for _ in 0..60 {
                tokio::time::advance(Duration::from_secs(30)).await;
                store.reconcile().await;
            }
            let calls = std::mem::take(&mut transport.lock().guid_calls);
            assert!(calls.len() <= 60 * 4);
            assert_eq!(first.iter().chain(&calls).flatten().collect::<HashSet<_>>().len(), 31 * 50);

            // What is not on screen comes up less and less often.
            let elsewhere =
                |calls: &[Vec<String>]| calls.iter().flatten().filter(|guid| !of_open.contains(*guid)).count();
            for _ in 0..360 {
                tokio::time::advance(Duration::from_secs(30)).await;
                store.reconcile().await;
            }
            let later = std::mem::take(&mut transport.lock().guid_calls);
            let half_hour = elsewhere(&later[later.len() - later.len() / 6..]);
            assert!(half_hour * 3 < elsewhere(&calls), "{half_hour} against {}", elsewhere(&calls));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn pages_past_a_moment_that_holds_more_than_a_page() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            transport.lock().messages.push(message("b", "first", 1, false));
            for index in 0..1200 {
                transport.lock().messages.push(message("b", &format!("import {index}"), 5000, false));
            }
            let store = paged(&transport).await;
            assert_eq!(texts(&store, "b").len(), 50);
            store.load_older("b", true).await;
            store.load_older("b", true).await;
            assert_eq!(texts(&store, "b").iter().collect::<HashSet<_>>().len(), 1201);
            assert_eq!(store.state().reach.get("b"), Some(&Reach::Whole));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn catches_up_although_the_server_refuses_the_open_thread() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = paged(&transport).await;
            {
                let mut fake = transport.lock();
                fake.missing_chats.push("a".into());
                fake.messages.push(message("b", "still here", now_ms(), false));
            }
            store.reconcile().await;
            assert_eq!(texts(&store, "b"), ["still here"]);
            assert_eq!(store.state().error, None);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn moves_on_when_the_open_chat_is_gone_from_the_mac() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = paged(&transport).await;
            let mut events = store.events();
            transport.lock().chats.retain(|chat| chat.guid != "a");
            store.reconcile().await;
            assert_eq!(store.state().selected_chat.as_deref(), Some("b"));
            assert!(drain(&mut events).contains(&StoreEvent::Selection));
            assert!(!store.state().messages.contains_key("a"));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn pages_every_thread_again_when_the_table_was_rebuilt_or_is_far_ahead() {
            for rebuilt in [true, false] {
                let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
                transport
                    .lock()
                    .messages
                    .extend((0..3).map(|index| message("b", &format!("before {index}"), index + 1, false)));
                let store = paged(&transport).await;
                {
                    let mut fake = transport.lock();
                    if rebuilt {
                        fake.messages.clear();
                    }
                    let count = if rebuilt { 5 } else { REPAGE_ROWS as i64 + 1 };
                    fake.messages
                        .extend((0..count).map(|index| message("b", &format!("after {index}"), 1000 + index, false)));
                }
                store.reconcile().await;
                assert!(transport.lock().row_calls.is_empty());
                assert_eq!(store.state().reach.get("b"), None);
                store.select_chat(Some("b")).await;
                let rows = texts(&store, "b");
                assert_eq!(rows.len(), if rebuilt { 5 } else { 50 });
                assert!(rows.iter().all(|text| text.starts_with("after")));
                store.stop().await;
            }
        }

        #[tokio::test(start_paused = true)]
        async fn picks_up_receipts_and_edits_the_socket_missed() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            transport.lock().messages.extend([message("b", "sent", 100, true), message("b", "typo", 200, true)]);
            let store = paged(&transport).await;
            {
                let mut fake = transport.lock();
                fake.messages[0].date_read = Some(now_ms());
                fake.messages[1].text = "fixed".into();
                fake.messages[1].date_edited = Some(now_ms());
            }
            store.reconcile().await;
            assert_eq!(texts(&store, "b"), ["sent", "fixed"]);
            assert!(store.state().messages["b"][0].date_read.is_some());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn drops_a_message_deleted_on_the_mac_from_the_open_thread() {
            let transport = FakeTransport::new(vec![chat("a", 2000)]);
            transport
                .lock()
                .messages
                .extend((0..3).map(|index| message("a", &format!("row {index}"), index + 1, false)));
            let store = paged(&transport).await;
            transport.lock().messages.remove(1);
            store.reconcile().await;
            assert_eq!(texts(&store, "a"), ["row 0", "row 2"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_pass_that_sees_a_new_message_before_the_socket_still_announces_it() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = paged(&transport).await;
            let mut events = store.events();
            let fresh = message("b", "hello", now_ms(), false);
            transport.lock().messages.extend([message("b", "yesterday", now_ms() - 86_400_000, false), fresh.clone()]);
            store.reconcile().await;
            transport.emit(TransportEvent::Message(fresh));
            settle(&store).await;
            let announced = drain(&mut events).iter().filter(|event| matches!(event, StoreEvent::Incoming(_))).count();
            assert_eq!(announced, 1);
            store.stop().await;
        }

        fn announced(events: &mut broadcast::Receiver<StoreEvent>) -> Vec<String> {
            let incoming = drain(events).into_iter().filter_map(|event| {
                if let StoreEvent::Incoming(incoming) = event { Some(incoming.message.text.clone()) } else { None }
            });
            incoming.collect()
        }

        #[tokio::test(start_paused = true)]
        async fn announces_every_message_of_a_burst_the_chat_list_was_ahead_of() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = paged(&transport).await;
            let mut events = store.events();
            let now = now_ms();
            let burst = [
                message("b", "one", now, false),
                message("b", "two", now + 1, false),
                message("b", "answered on the phone", now + 2, true),
            ];
            transport.lock().messages.extend(burst);
            store.reconcile().await;
            assert_eq!(announced(&mut events), ["one", "two"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_message_is_announced_once_however_often_its_row_goes_and_comes_back() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = paged(&transport).await;
            let mut events = store.events();
            let new = message("b", "new", now_ms(), false);
            transport.lock().messages.push(new.clone());
            transport.emit(TransportEvent::Message(new.clone()));
            settle(&store).await;
            assert_eq!(announced(&mut events), ["new"]);

            store.repage_all();
            store.inner.update(|state, _| state.messages.clear());
            store.load_older("b", true).await;
            store.inner.update(|state, _| state.messages.clear());
            transport.emit(TransportEvent::Message(new.clone()));
            store.apply_swept(vec![new], Arrival::CatchUp);
            settle(&store).await;
            assert!(announced(&mut events).is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn the_first_page_of_a_thread_is_no_news_but_what_comes_right_after_is() {
            let dir =
                std::env::temp_dir().join(format!("messages-store-news-{}-{}", std::process::id(), fastrand::u64(..)));
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let new = message("b", "new", now_ms(), false);
            transport.lock().messages.extend([
                message("b", "old", 5, false),
                message("a", "just before", now_ms(), false),
                new.clone(),
            ]);
            let cache = || StoreOptions { cache: Some(Arc::new(StateCache::new(&dir))), ..options() };
            let store = store_with(&transport, cache());
            let mut events = store.events();
            store.start().await;
            store.load_older("b", true).await;
            settle(&store).await;
            assert!(announced(&mut events).is_empty());
            // The page was ahead of the socket.
            transport.emit(TransportEvent::Message(new.clone()));
            settle(&store).await;
            assert_eq!(announced(&mut events), ["new"]);
            store.inner.schedule_cache();
            store.stop().await;

            // Launched again at once, what was here is not news a second time.
            let store = store_with(&transport, cache());
            let mut events = store.events();
            store.start().await;
            store.reconcile().await;
            store.apply_swept(vec![new], Arrival::CatchUp);
            settle(&store).await;
            assert!(announced(&mut events).is_empty());
            store.stop().await;
            std::fs::remove_dir_all(&dir).ok();
        }

        #[tokio::test(start_paused = true)]
        async fn a_row_the_socket_never_named_is_announced_within_seconds() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store =
                started(&transport, StoreOptions { warm_chats: Some(0), reconcile_every_ms: None, ..options() }).await;
            let mut events = store.events();
            let passes = transport.lock().change_calls;
            transport.lock().messages.push(message("b", "a minute late", now_ms() - 60_000, false));
            tokio::time::sleep(Duration::from_secs(6)).await;
            settle(&store).await;
            assert_eq!(announced(&mut events), ["a minute late"]);
            assert_eq!(transport.lock().change_calls, passes);
            tokio::time::sleep(Duration::from_secs(26)).await;
            settle(&store).await;
            assert_eq!(transport.lock().change_calls, passes + 1);
            assert!(announced(&mut events).is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_late_row_shows_in_the_list_without_its_thread() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            assert!(!store.state().reach.contains_key("b"));
            let mut events = store.events();
            transport.lock().chats.push(chat("c", 0));
            let (known, unknown) = (now_ms() - 60_000, now_ms() - 50_000);
            transport
                .lock()
                .messages
                .extend([message("b", "late", known, false), message("c", "first ever", unknown, false)]);
            store.look_for_rows().await;
            settle(&store).await;
            assert_eq!(announced(&mut events), ["late", "first ever"]);
            {
                let state = store.state();
                for (guid, text, date) in [("b", "late", known), ("c", "first ever", unknown)] {
                    let row = state.chat(guid).unwrap();
                    assert_eq!(
                        (row.last_message.as_ref().unwrap().text.as_str(), row.last_activity, row.unread),
                        (text, date, true)
                    );
                    assert!(!state.reach.contains_key(guid) && !state.messages.contains_key(guid));
                }
                assert_eq!(state.chats[0].guid, "c");
            }
            transport.lock().messages.push(message("b", "written on the phone", now_ms() - 40_000, true));
            store.look_for_rows().await;
            assert_eq!(store.state().chat("b").unwrap().last_message.as_ref().unwrap().text, "written on the phone");
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn the_pass_asks_what_was_read_before_it_places_a_chat_that_was_waited_for() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            let mut events = store.events();
            let late = now_ms() - 60_000;
            transport
                .lock()
                .messages
                .extend([message("new", "read on the phone", late, false), message("new", "unread", late + 1, false)]);
            store.look_for_rows().await;
            assert_eq!(announced(&mut events), [""; 0]);
            {
                let mut fake = transport.lock();
                fake.chats.push(chat("new", 0));
                fake.messages.iter_mut().find(|item| item.text == "read on the phone").unwrap().date_read =
                    Some(late + 5_000);
            }
            store.reconcile().await;
            settle(&store).await;
            assert_eq!(announced(&mut events), ["unread"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_row_older_than_what_was_read_here_announces_nothing() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            let mut events = store.events();
            let now = now_ms();
            transport
                .lock()
                .messages
                .extend((0..i64::from(PAGE)).map(|n| message("b", "read here", now - 50_000 + n, false)));
            store.open_chat("b").await;
            settle(&store).await;
            assert!(!unread(&store, "b"));
            store.select_chat(Some("a")).await;
            // The poll gets to one of them before the rows that were read, and to one after.
            {
                let messages = &mut transport.lock().messages;
                messages.insert(messages.len() - PAGE as usize, message("b", "outside the page", now - 60_000, false));
                messages.push(message("b", "outside the page", now - 60_000, false));
            }
            for _ in 0..2 {
                store.look_for_rows().await;
                store.reconcile().await;
                settle(&store).await;
            }
            assert_eq!(announced(&mut events), [""; 0]);
            assert!(!unread(&store, "b"));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn what_waited_for_its_chat_too_long_is_no_news() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            let mut events = store.events();
            transport.lock().messages.push(message("new", "nearly old", now_ms() - 105_000, false));
            store.look_for_rows().await;
            tokio::time::sleep(Duration::from_secs(16)).await;
            transport.emit(TransportEvent::Chat(chat("new", 0)));
            settle(&store).await;
            assert_eq!(announced(&mut events), [""; 0]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn slow_looks_do_not_put_off_the_pass() {
            let transport = FakeTransport::new(vec![chat("a", 2000)]);
            let store =
                started(&transport, StoreOptions { warm_chats: Some(0), reconcile_every_ms: None, ..options() }).await;
            let passes = transport.lock().change_calls;
            transport.lock().rows_delay_ms = 2_000;
            tokio::time::sleep(Duration::from_secs(35)).await;
            assert_eq!(transport.lock().change_calls, passes + 1);
            tokio::time::sleep(Duration::from_secs(30)).await;
            assert_eq!(transport.lock().change_calls, passes + 2);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn what_was_read_while_it_waited_for_its_chat_is_no_news() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            let mut events = store.events();
            let late = now_ms() - 60_000;
            let waiting = [
                message("new", "read on the phone", late, false),
                message("new", "unread", late + 1, false),
                message("other", "answered on the phone", late, false),
            ];
            transport.lock().messages.extend(waiting);
            store.look_for_rows().await;
            assert_eq!(announced(&mut events), [""; 0]);

            {
                let mut fake = transport.lock();
                fake.chats.extend([chat("new", 0), chat("other", 0)]);
                fake.messages.iter_mut().find(|item| item.text == "read on the phone").unwrap().date_read =
                    Some(late + 5_000);
                fake.messages.extend([
                    message("new", "next", late + 10_000, false),
                    message("other", "the answer", late + 10_000, true),
                ]);
            }
            store.look_for_rows().await;
            settle(&store).await;
            assert_eq!(announced(&mut events), ["unread", "next"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_change_to_a_message_is_no_news() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let history = message("b", "a minute ago", now_ms() - 60_000, false);
            transport.lock().messages.push(history.clone());
            let store = paged(&transport).await;
            let mut events = store.events();
            let edited = Message { text: "edited".into(), date_edited: Some(now_ms()), ..history.clone() };
            let reaction = Reaction {
                target_guid: history.guid.clone(),
                kind: TapbackKind::Love,
                emoji: None,
                removed: false,
                part: 0,
            };
            let tapback = Message { reaction: Some(reaction), ..message("b", "loved", now_ms(), false) };
            let unseen = message("b", "stored a while ago", now_ms() - 30_000, false);
            for changed in [edited, tapback, unseen] {
                transport.emit(TransportEvent::MessageChanged(changed));
            }
            settle(&store).await;
            assert_eq!(texts(&store, "b"), ["edited", "stored a while ago"]);
            assert_eq!(store.state().messages["b"][0].tapbacks.len(), 1);
            assert!(announced(&mut events).is_empty());

            transport.emit(TransportEvent::Message(message("b", "new", now_ms(), false)));
            settle(&store).await;
            assert_eq!(announced(&mut events), ["new"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn what_the_run_before_had_is_never_news_again() {
            let dir = crate::dedupe::tests::TestDir::new("known");
            let cache = || StoreOptions {
                cache: Some(Arc::new(StateCache::new(&dir.join("cache")))),
                warm_chats: Some(0),
                ..options()
            };
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000), chat("c", 900)]);
            // Newer than the thread it is in, so the socket makes news of it at any age.
            let last = message("b", "last of a chat nobody opened", now_ms() - 10 * 60_000, false);
            transport.lock().messages.push(last.clone());
            let store = started(&transport, cache()).await;
            let mut events = store.events();
            let two = [message("c", "one", now_ms(), false), message("c", "two", now_ms() + 1, false)];
            for new in &two {
                transport.lock().messages.push(new.clone());
                transport.emit(TransportEvent::Message(new.clone()));
            }
            settle(&store).await;
            assert_eq!(announced(&mut events), ["one", "two"]);
            store.inner.schedule_cache();
            store.stop().await;

            let store = store_with(&transport, cache());
            let mut events = store.events();
            store.start().await;
            assert!(!store.state().reach.contains_key("b"));
            for known in two.iter().chain([&last]) {
                transport.emit(TransportEvent::Message(known.clone()));
            }
            store.apply_swept(two.to_vec(), Arrival::CatchUp);
            settle(&store).await;
            assert_eq!(announced(&mut events), [""; 0]);
            let missed = message("b", "missed", now_ms(), false);
            transport.emit(TransportEvent::Message(missed));
            settle(&store).await;
            assert_eq!(announced(&mut events), ["missed"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn what_was_news_once_is_none_two_launches_later() {
            for repeated in [false, true] {
                let dir = crate::dedupe::tests::TestDir::new("known-for-long");
                let cache = || StoreOptions {
                    cache: Some(Arc::new(StateCache::new(&dir.join("cache")))),
                    warm_chats: Some(0),
                    ..options()
                };
                let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
                let store = started(&transport, cache()).await;
                let mut events = store.events();
                let now = now_ms();
                let news: Vec<Message> =
                    (0..3).map(|index| message("b", &format!("news {index}"), now + index, false)).collect();
                for new in &news {
                    transport.lock().messages.push(new.clone());
                    transport.emit(TransportEvent::Message(new.clone()));
                }
                settle(&store).await;
                assert_eq!(announced(&mut events).len(), 3);
                store.stop().await;

                let store = started(&transport, cache()).await;
                let mut events = store.events();
                if repeated {
                    transport.emit(TransportEvent::Message(news[2].clone()));
                    settle(&store).await;
                    // One more, and `news 2` is no longer the row the chat list keeps.
                    let last = message("b", "last", now + 10, true);
                    transport.lock().messages.push(last.clone());
                    transport.emit(TransportEvent::Message(last));
                    settle(&store).await;
                    store.inner.private.lock().announced.order.retain(|guid| *guid == news[2].guid);
                }
                assert_eq!(announced(&mut events), [""; 0]);
                store.stop().await;

                let store = started(&transport, cache()).await;
                let mut events = store.events();
                let again = if repeated { &news[2..] } else { &news[..] };
                for new in again {
                    transport.emit(TransportEvent::Message(new.clone()));
                }
                settle(&store).await;
                assert_eq!(announced(&mut events), [""; 0]);
                assert!(store.inner.private.lock().announced.order.len() <= ANNOUNCED);
                store.stop().await;
            }
        }

        #[tokio::test]
        async fn the_news_that_is_remembered_is_bounded_and_the_oldest_goes_first() {
            let mut announced = Announced::default();
            for index in 0..=ANNOUNCED {
                assert!(announced.insert(&index.to_string()));
            }
            assert_eq!((announced.order.len(), announced.guids.len()), (ANNOUNCED, ANNOUNCED));
            assert!(!announced.insert("1") && announced.insert("0"));
        }

        #[tokio::test(start_paused = true)]
        async fn reading_a_thread_again_does_not_make_news_of_its_history() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let recent = Message { attachment_pending: true, ..message("a", "a minute ago", now_ms() - 60_000, false) };
            transport.lock().messages.push(recent.clone());
            let store = store_with(&transport, options());
            let mut events = store.events();
            store.start().await;
            store.reconcile().await;
            tokio::time::advance(Duration::from_secs(1)).await;
            transport.lock().messages[0].date_edited = Some(now_ms());
            store.reconcile().await;
            assert!(store.state().messages["a"][0].date_edited.is_some());
            assert!(announced(&mut events).is_empty());

            // One stored since is, although it comes with the page of the open thread.
            transport.lock().messages.push(message("a", "new", now_ms(), false));
            store.reconcile().await;
            store.reconcile().await;
            assert_eq!(announced(&mut events), ["new"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_chat_that_comes_with_a_later_message_read_or_written_elsewhere_announces_nothing() {
            let transport = FakeTransport::new(vec![chat("a", 2000)]);
            let store = started(&transport, options()).await;
            let mut events = store.events();
            let now = now_ms();
            for guid in ["read", "answered", "unread"] {
                transport.emit(TransportEvent::Message(message(guid, guid, now, false)));
            }
            settle(&store).await;
            let with = |guid: &str, last: Message| Chat { last_message: Some(last), ..chat(guid, now + 1) };
            transport.lock().chats.extend([
                with("read", Message { date_read: Some(now + 1), ..message("read", "later", now + 1, false) }),
                with("answered", message("answered", "ok", now + 1, true)),
                with("unread", message("unread", "later", now + 1, false)),
            ]);
            store.refresh_chats().await.unwrap();
            assert_eq!(announced(&mut events), ["unread"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn the_first_message_of_a_chat_waits_for_the_chat_to_be_announced() {
            let prefs = HashMap::from([("quiet".to_owned(), ChatPrefs { muted: Some(true), ..ChatPrefs::default() })]);
            let transport = FakeTransport::new(vec![chat("a", 2000)]);
            let store = started(&transport, StoreOptions { prefs, ..options() }).await;
            let mut events = store.events();
            let say = |guid: &str, text: &str| TransportEvent::Message(message(guid, text, now_ms(), false));
            let hello = say("late", "hello");
            for event in [hello.clone(), hello, say("late", "anyone?"), say("quiet", "psst"), say("read", "never mind")]
            {
                transport.emit(event);
            }
            settle(&store).await;
            assert!(announced(&mut events).is_empty());

            let TransportEvent::Message(read) = say("read", "") else { unreachable!() };
            let guid = store.state().messages["read"][0].guid.clone();
            transport.emit(TransportEvent::Message(Message {
                guid,
                text: "never mind".into(),
                date_read: Some(now_ms()),
                ..read
            }));
            settle(&store).await;
            transport.lock().chats.extend([chat("late", 3000), chat("quiet", 3000), chat("read", 3000)]);
            store.reconcile().await;
            settle(&store).await;
            assert_eq!(announced(&mut events), ["hello", "anyone?"]);
            store.reconcile().await;
            assert!(announced(&mut events).is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_pass_announces_what_it_finds_in_a_thread_nobody_opened() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.reconcile().await;
            let mut events = store.events();
            transport
                .lock()
                .messages
                .extend([message("b", "missed", now_ms(), false), message("b", "imported", 5, false)]);
            store.reconcile().await;
            store.load_older("b", true).await;
            settle(&store).await;
            assert_eq!(announced(&mut events), ["missed"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn paging_a_thread_leaves_what_was_read_or_marked_unread_as_it_was() {
            let transport = FakeTransport::new(vec![chat("a", 3000), chat("b", 2000), chat("c", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            let now = now_ms();
            let on_phone = Message { date_read: Some(now), ..message("c", "read on the phone", now, false) };
            transport.lock().messages.extend([message("b", "read here", now, false), on_phone]);
            store.inner.private.lock().read_locally.insert("b".into(), now);
            let mut events = store.events();
            store.load_older("b", true).await;
            store.load_older("c", true).await;
            assert_eq!(announced(&mut events), [""; 0]);
            assert!(!unread(&store, "b") && !unread(&store, "c"));

            store.inner.update(|state, _| state.messages.clear());
            store.repage_all();
            store.mark_unread("c").await;
            store.load_older("c", true).await;
            assert!(unread(&store, "c"));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn drops_a_chat_deleted_on_the_mac_and_keeps_one_the_socket_added_during_the_pass() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            {
                let mut fake = transport.lock();
                fake.chats.retain(|chat| chat.guid != "b");
                fake.action_delay_ms = 10;
            }
            let pass = store.reconcile();
            tokio::pin!(pass);
            assert!(futures_util::poll!(pass.as_mut()).is_pending());
            // The list is in flight when a chat started on the phone lands through the socket.
            tokio::time::advance(Duration::from_millis(1)).await;
            transport.emit(TransportEvent::Chat(chat("c", now_ms())));
            pass.await;
            let guids: Vec<String> = store.state().chats.iter().map(|chat| chat.guid.clone()).collect();
            assert_eq!(guids, ["c", "a"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn says_so_after_three_failed_passes_and_clears_it_on_the_next() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            transport.lock().list_failure = Some(TransportError::Network("fetch failed".into()));
            let mut events = store.events();
            store.reconcile().await;
            store.reconcile().await;
            assert_eq!(store.state().connection_error, None);
            store.reconcile().await;
            assert_eq!(store.state().status, ConnectionStatus::Online);
            assert_eq!(store.state().connection_error.as_deref(), Some("Could not refresh from the Mac."));
            assert!(drain(&mut events).contains(&StoreEvent::Connection));

            transport.lock().list_failure = None;
            store.reconcile().await;
            assert_eq!(store.state().connection_error, None);
            assert!(drain(&mut events).contains(&StoreEvent::Connection));
            store.stop().await;
        }
    }

    mod granularity {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn typing_touches_only_its_own_chat() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            settle(&store).await;
            let mut events = store.events();
            transport.emit(TransportEvent::Typing { chat_guid: "b".into(), typing: true });
            settle(&store).await;
            assert_eq!(drain(&mut events), [StoreEvent::Typing("b".into())]);
            store.set_draft("a", "h");
            assert_eq!(drain(&mut events), [StoreEvent::Draft("a".into())]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_message_in_one_chat_leaves_the_other_alone() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            settle(&store).await;
            let mut events = store.events();
            transport.emit(TransportEvent::Message(message("b", "hi", 1500, false)));
            settle(&store).await;
            let seen = drain(&mut events);
            assert!(seen.contains(&StoreEvent::Thread("b".into())));
            assert!(seen.contains(&StoreEvent::Chat("b".into())));
            assert!(!seen.contains(&StoreEvent::ChatList), "b stays below a, so the list keeps its order");
            assert!(
                !seen
                    .iter()
                    .any(|event| matches!(event, StoreEvent::Chat(guid) | StoreEvent::Thread(guid) if guid == "a"))
            );

            // Newer than a: the row moves, which the list has to know about.
            transport.emit(TransportEvent::Message(message("b", "again", 3000, false)));
            settle(&store).await;
            assert!(drain(&mut events).contains(&StoreEvent::ChatList));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_tapback_repaints_one_message() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let target = message("a", "hello", 900, false);
            transport.lock().messages.push(target.clone());
            let store = started(&transport, options()).await;
            settle(&store).await;
            let mut events = store.events();
            let reaction = Message {
                guid: "reaction-1".into(),
                reaction: Some(Reaction {
                    target_guid: target.guid.clone(),
                    kind: TapbackKind::Love,
                    emoji: None,
                    removed: false,
                    part: 0,
                }),
                ..message("a", "", 950, true)
            };
            transport.emit(TransportEvent::Message(reaction));
            settle(&store).await;
            assert_eq!(
                drain(&mut events),
                [StoreEvent::Message { chat_guid: "a".into(), message_guid: target.guid.clone() }]
            );
            store.stop().await;
        }
    }

    mod names {
        use super::*;

        fn casey(name: &str) -> Vec<Contact> {
            vec![Contact {
                id: "1".into(),
                name: name.into(),
                addresses: vec!["+1 (555) 555-0100".into()],
                avatar: None,
            }]
        }

        #[tokio::test(start_paused = true)]
        async fn a_changed_address_book_renames_the_rows_already_here() {
            let group = Chat {
                is_group: true,
                participants: vec![handle("+15555550100"), handle("+15555550199")],
                ..chat("g", 1000)
            };
            let transport = FakeTransport::new(vec![group]);
            let said = Message { sender: Some(handle("+15555550100")), ..message("g", "hi", 10, false) };
            let liked = Message {
                tapbacks: vec![Tapback {
                    guid: "t".into(),
                    kind: TapbackKind::Love,
                    emoji: None,
                    from_me: false,
                    sender: Some(handle("+15555550100")),
                    part: 0,
                }],
                ..message("g", "ok", 20, true)
            };
            transport.lock().messages.extend([said, liked]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            settle(&store).await;
            assert_eq!(store.state().messages["g"][0].sender.as_ref().unwrap().name, None);

            for name in ["Casey", "Casey Jones"] {
                transport.lock().next_contacts = Some(casey(name));
                let mut events = store.events();
                store.reconcile().await;
                settle(&store).await;
                let events = drain(&mut events);
                let state = store.state();
                assert_eq!(state.contacts[0].name, name);
                assert_eq!(state.chats[0].participants[0].name.as_deref(), Some(name));
                assert_eq!(state.chats[0].participants[1].name, None);
                assert_eq!(state.messages["g"][0].sender.as_ref().unwrap().name.as_deref(), Some(name));
                assert_eq!(state.messages["g"][1].tapbacks[0].sender.as_ref().unwrap().name.as_deref(), Some(name));
                assert!(events.contains(&StoreEvent::Contacts) && events.contains(&StoreEvent::Thread("g".into())));
            }
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_rename_between_two_pages_of_the_chat_list_stands() {
            let with =
                |guid: &str| Chat { participants: vec![handle("+15555550100")], is_group: true, ..chat(guid, 1000) };
            let transport = FakeTransport::new(vec![with("g"), with("h")]);
            transport.lock().next_contacts = Some(casey("Casey"));
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            settle(&store).await;
            {
                let mut fake = transport.lock();
                (fake.chat_page, fake.chat_page_delay_ms, fake.contacts_delay_ms) = (1, 1000, 500);
                fake.next_contacts = Some(casey("Casey Jones"));
                // As the transport labels them with what it knew when it read them.
                fake.chats.iter_mut().for_each(|chat| chat.participants[0].name = Some("Casey".into()));
            }
            store.reconcile().await;
            settle(&store).await;
            {
                let state = store.state();
                for chat in &state.chats {
                    assert_eq!(chat.participants[0].name.as_deref(), Some("Casey Jones"), "{}", chat.guid);
                }
            }
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_number_that_can_be_two_people_names_neither() {
            let with = |guid: &str, address: &str| Chat { participants: vec![handle(address)], ..chat(guid, 1000) };
            let transport = FakeTransport::new(vec![with("es", "+34612345678"), with("bare", "612345678")]);
            transport
                .lock()
                .messages
                .push(Message { sender: Some(handle("+34612345678")), ..message("es", "hi", 10, false) });
            let card = Contact {
                id: "1".into(),
                name: "Marta".into(),
                addresses: vec!["612345678".into()],
                avatar: Some("/marta.jpg".into()),
            };
            transport.lock().next_contacts = Some(vec![card]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.reconcile().await;
            settle(&store).await;
            let shown = |guid: &str| {
                let state = store.state();
                let who = &state.chat(guid).unwrap().participants[0];
                (who.name.clone(), who.avatar.clone())
            };
            let said_by = || store.state().messages["es"][0].sender.as_ref().unwrap().name.clone();
            let marta = (Some("Marta".to_owned()), Some("/marta.jpg".to_owned()));
            assert_eq!((shown("es"), shown("bare"), said_by()), (marta.clone(), marta.clone(), marta.0.clone()));

            // Now it can be someone in France as well.
            transport.emit(TransportEvent::Chat(with("fr", "+33612345678")));
            settle(&store).await;
            assert_eq!((shown("es"), shown("fr"), said_by()), ((None, None), (None, None), None));
            assert_eq!(shown("bare"), marta);
            {
                let state = store.state();
                assert_eq!(conversation_guid(&state.grouping, "es"), "es");
            }

            transport.emit(TransportEvent::ChatRemoved { chat_guid: "fr".into() });
            settle(&store).await;
            assert_eq!((shown("es"), said_by()), (marta.clone(), marta.0));
            store.stop().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn catches_up_while_the_address_book_is_still_being_read() {
        let transport = FakeTransport::new(vec![chat("a", 2000)]);
        let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
        transport.lock().contacts_delay_ms = 300_000;
        transport.lock().messages.push(message("a", "hello", 5000, false));
        let asked = tokio::time::Instant::now();
        store.reconcile().await;
        assert_eq!(texts(&store, "a"), ["hello"]);
        assert_eq!(asked.elapsed(), Duration::ZERO);
        store.stop().await;
    }

    mod conversations {
        use super::*;
        use crate::conversations::conversation_chats;

        #[tokio::test(start_paused = true)]
        async fn folds_two_chats_with_the_same_person_into_one_replies_to_the_newer_one_and_reads_both() {
            let mut phone = chat("any;-;+32470000001", 5000);
            let mut email = chat("any;-;papa@example.com", 1000);
            phone.participants = vec![handle("+32470000001")];
            email.participants = vec![handle("papa@example.com")];
            email.unread = true;
            let transport = FakeTransport::new(vec![phone.clone(), email.clone(), chat("c", 100)]);
            transport.lock().messages.extend([
                message(&email.guid, "from the email", 900, false),
                message(&phone.guid, "from the phone", 4900, false),
            ]);
            let store = started(&transport, options()).await;
            transport.emit(TransportEvent::Contacts(vec![Contact {
                id: "papa".into(),
                name: "Papa".into(),
                addresses: vec!["+32 470 00 00 01".into(), "papa@example.com".into()],
                avatar: None,
            }]));
            settle(&store).await;

            assert_eq!(
                store.state().grouping.merged.get(&phone.guid),
                Some(&vec![phone.guid.clone(), email.guid.clone()])
            );
            assert_eq!(store.state().grouping.primary_of.get(&email.guid), Some(&phone.guid));
            store.select_chat(Some(&email.guid)).await;
            assert_eq!(store.state().selected_chat.as_ref(), Some(&phone.guid));
            let merged: Vec<String> =
                conversation_messages(&store.state(), &phone.guid).iter().map(|item| item.text.clone()).collect();
            assert_eq!(merged, ["from the email", "from the phone"]);
            let rows: Vec<String> = conversation_chats(&store.state()).iter().map(|item| item.guid.clone()).collect();
            assert_eq!(rows, [phone.guid.clone(), "c".to_owned()]);
            store.engage(&email.guid);
            settle(&store).await;
            assert!(!unread(&store, &email.guid));

            store.send(&phone.guid, "hello", None);
            settle(&store).await;
            assert_eq!(transport.lock().messages.last().map(|item| item.chat_guid.clone()), Some(phone.guid.clone()));
            store.stop().await;
        }
    }

    mod attachments {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn keeps_the_size_read_from_the_file_header_when_the_server_sends_the_message_again() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let mut server = media("a", "att-1", 5000, 1000, "image/gif");
            // chat.db reports the pixels the way they are stored, so a portrait photo arrives as a landscape box.
            server.attachments[0].width = Some(1200);
            server.attachments[0].height = Some(800);
            transport.lock().messages = vec![server.clone()];
            let bytes = [b"GIF89a".as_slice(), &[240, 0, 180, 0]].concat();
            let source = format!(
                "data:image/gif;base64,{}",
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
            );
            transport.lock().attachment_source = Some(source.clone());
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.select_chat(Some("a")).await;
            store.attachment_src("a", &server.guid, "att-1", "clip.gif", Some("image/gif")).await.unwrap();
            let shown = |store: &MessagesStore| store.state().messages["a"][0].attachments[0].clone();
            let first = shown(&store);
            assert_eq!((first.width, first.height, first.measured), (Some(240), Some(180), true));

            store.apply_message(server, Arrival::CatchUp);
            let again = shown(&store);
            assert_eq!((again.width, again.height), (Some(240), Some(180)));
            assert_eq!(again.local_path, Some(PathBuf::from(source)));
            store.stop().await;
        }
    }

    mod downloads {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn says_that_an_attachment_got_further_and_keeps_nothing_once_it_is_over() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let message = media("a", "att-1", 5000, 1000, "video/mp4");
            transport.lock().messages = vec![message.clone()];
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.select_chat(Some("a")).await;
            transport.lock().action_delay_ms = 100;
            let mut events = store.events();
            let mut told = || {
                drain(&mut events).into_iter().filter(|event| *event == StoreEvent::Download("att-1".into())).count()
            };
            for (name, mime, total) in [("clip.mp4", "video/mp4", Some(1000)), ("photo.heic", "image/heic", None)] {
                let download = store.attachment_src("a", &message.guid, "att-1", name, Some(mime));
                let look = async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    store.state().downloads.get("att-1").copied()
                };
                let (done, halfway) = tokio::join!(download, look);
                done.unwrap();
                assert_eq!(halfway, Some(DownloadProgress { received: 250, total }), "{name}");
                assert_eq!((told(), store.state().downloads.len()), (2, 0));
            }
            store.stop().await;
        }
    }

    mod read_receipts {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn tells_the_server_when_a_message_lands_in_the_open_thread() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            transport.lock().server_info = private_api();
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            assert_eq!(store.state().selected_chat.as_deref(), Some("a"));

            // Open but untouched: the message stays unread so the phone still rings.
            transport.emit(TransportEvent::Message(message("a", "idle", 2500, false)));
            settle(&store).await;
            assert!(unread(&store, "a"));
            assert!(transport.lock().mark_read_calls.is_empty());

            store.engage("a");
            settle(&store).await;
            assert!(!unread(&store, "a"));
            assert_eq!(transport.lock().mark_read_calls, ["a"]);

            transport.emit(TransportEvent::Message(message("a", "hi", 3000, false)));
            settle(&store).await;
            assert!(!unread(&store, "a"));
            assert_eq!(transport.lock().mark_read_calls, ["a", "a"]);

            // A minute without touching the thread and it stops reading.
            tokio::time::advance(ENGAGED_FOR).await;
            transport.emit(TransportEvent::Message(message("a", "still there?", 3500, false)));
            settle(&store).await;
            assert!(unread(&store, "a"));
            assert_eq!(transport.lock().mark_read_calls, ["a", "a"]);

            // One for a thread that is not open waits for the thread to be used.
            transport.emit(TransportEvent::Message(message("b", "later", 4000, false)));
            settle(&store).await;
            assert!(unread(&store, "b"));
            assert_eq!(transport.lock().mark_read_calls, ["a", "a"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn clears_the_dot_when_the_newest_message_comes_back_read_on_another_device() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            let incoming = message("b", "hi", 3000, false);
            transport.emit(TransportEvent::Message(incoming.clone()));
            settle(&store).await;
            assert!(unread(&store, "b"));

            transport.emit(TransportEvent::Message(Message { date_read: Some(3500), ..incoming }));
            settle(&store).await;
            assert!(!unread(&store, "b"));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_chat_read_here_stays_read_while_the_mac_still_says_unread_until_something_new_arrives() {
            // No private API: the Mac never records the read, so every list it serves keeps the newest incoming message unread.
            let transport = FakeTransport::new(vec![chat("a", 2000), Chat { unread: true, ..chat("b", 1000) }]);
            transport.lock().messages.push(Message { date_read: None, ..message("b", "hey", 1500, false) });
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            assert!(unread(&store, "b"));

            store.open_chat("b").await;
            settle(&store).await;
            assert!(!unread(&store, "b"));
            store.reconcile().await;
            assert!(!unread(&store, "b"), "the list came back and put the dot back");

            transport.lock().messages.push(message("b", "one more", now_ms() + 1000, false));
            store.select_chat(Some("a")).await;
            store.reconcile().await;
            assert!(unread(&store, "b"), "a newer message is unread again");
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn keeps_a_chat_marked_unread_across_a_re_read_of_the_list() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.mark_unread("b").await;
            store.reconcile().await;
            assert!(unread(&store, "b"));
            store.mark_read("b").await;
            store.reconcile().await;
            assert!(!unread(&store, "b"));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn turns_them_off_without_telling_the_server_and_back_on_again() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().server_info = private_api();
            let store = started(&transport, options()).await;

            store.toggle_read_receipts("a");
            assert_eq!(store.state().chat("a").unwrap().read_receipts, Some(false));
            store.mark_unread("a").await;
            store.mark_read("a").await;
            assert!(!unread(&store, "a"));
            assert!(transport.lock().mark_read_calls.is_empty());

            store.toggle_read_receipts("a");
            store.mark_unread("a").await;
            store.mark_read("a").await;
            assert_eq!(transport.lock().mark_read_calls, ["a"]);
            store.stop().await;
        }
    }

    mod restarting {
        use super::*;

        /// Two chats worth thirty rows each, one of them carrying a photo.
        fn seeded() -> Arc<FakeTransport> {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            {
                let mut fake = transport.lock();
                for index in 0..30 {
                    fake.messages.push(message("a", &format!("a {index}"), index + 1, false));
                    fake.messages.push(message("b", &format!("b {index}"), index + 1, false));
                }
                fake.messages.push(media("b", "att-photo", 900, 1024, "image/jpeg"));
            }
            transport
        }

        #[tokio::test(start_paused = true)]
        async fn comes_back_on_the_cache_instead_of_pulling_the_threads_and_their_media_again() {
            let dir =
                std::env::temp_dir().join(format!("messages-store-cache-{}-{}", std::process::id(), fastrand::u64(..)));
            let first = seeded();
            let cache = Arc::new(StateCache::new(&dir));
            let store = started(&first, StoreOptions { cache: Some(cache.clone()), ..options() }).await;
            tokio::time::sleep(Duration::from_millis(5000)).await;
            assert_eq!(first.lock().attachment_calls, ["att-photo"]);
            assert_eq!(store.state().messages["b"].len(), 31);
            cache.flush().await;
            store.stop().await;

            let second = seeded();
            // The same Mac, so the same messages, and one that came in meanwhile.
            second.lock().messages = first.lock().messages.clone();
            second.lock().messages.push(message("b", "while closed", 5, false));
            let restarted =
                store_with(&second, StoreOptions { cache: Some(Arc::new(StateCache::new(&dir))), ..options() });
            restarted.start().await;
            tokio::time::sleep(Duration::from_millis(5000)).await;

            // Both threads came off disk, so the only page read is the reconcile's
            // safety net over the open one, and no attachment is fetched twice.
            assert_eq!(second.lock().load_calls, ["a"]);
            assert!(second.lock().attachment_calls.is_empty());
            assert_eq!(restarted.state().messages["b"].len(), 32);
            assert_eq!(
                restarted.state().messages["b"].last().unwrap().attachments[0].local_path,
                Some(PathBuf::from("/cache/att-photo.jpg"))
            );
            restarted.stop().await;
            std::fs::remove_dir_all(&dir).ok();
        }
    }

    mod chat_actions {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn drops_a_deleted_conversation_once_the_server_says_so_and_asks_once() {
            let transport = FakeTransport::new(vec![chat("a", 2000), chat("b", 1000)]);
            let store = started(&transport, options()).await;
            let guids =
                |store: &MessagesStore| store.state().chats.iter().map(|chat| chat.guid.clone()).collect::<Vec<_>>();
            for (failure, left) in [
                (Some(TransportError::Server { status: 500, message: "chat.db is locked".into() }), vec!["a", "b"]),
                (None, vec!["b"]),
            ] {
                {
                    let mut fake = transport.lock();
                    fake.delete_calls.clear();
                    fake.delete_failure = failure.clone();
                    fake.action_delay_ms = 10;
                }
                store.inner.update(|state, _| state.error = None);
                store.set_draft("a", "half a thought");
                let pending = store.delete_chat("a");
                tokio::pin!(pending);
                assert!(futures_util::poll!(pending.as_mut()).is_pending());
                store.delete_chat("a").await;
                assert_eq!(
                    (guids(&store), store.state().selected_chat.clone()),
                    (vec!["a".to_owned(), "b".to_owned()], Some("a".to_owned()))
                );
                pending.await;
                assert_eq!(guids(&store), left);
                assert_eq!(store.state().selected_chat.as_deref(), Some(left[0]));
                assert_eq!(store.state().drafts.contains_key("a"), failure.is_some());
                let said = failure.map(|_| "Not deleted: chat.db is locked".to_owned());
                assert_eq!(store.state().error, said);
                assert_eq!(transport.lock().delete_calls, ["a"]);
            }
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn renames_a_group_before_the_server_answers_and_reverts_when_it_fails() {
            let group = Chat {
                is_group: true,
                display_name: Some("Old".into()),
                participants: vec![handle("x"), handle("y")],
                ..chat("g", 1000)
            };
            let transport = FakeTransport::new(vec![group]);
            let store = started(&transport, options()).await;
            {
                let mut fake = transport.lock();
                fake.rename_failure =
                    Some(TransportError::Server { status: 400, message: "the server said no".into() });
                fake.action_delay_ms = 10;
            }
            let pending = store.rename_group("g", "New");
            tokio::pin!(pending);
            assert!(futures_util::poll!(pending.as_mut()).is_pending());
            assert_eq!(store.state().chats[0].display_name.as_deref(), Some("New"));
            pending.await;
            assert_eq!(store.state().chats[0].display_name.as_deref(), Some("Old"));
            assert_eq!(store.state().error.as_deref(), Some("the server said no"));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn selecting_a_conversation_leaves_it_unread_until_it_is_used() {
            let transport = FakeTransport::new(vec![chat("a", 2000), Chat { unread: true, ..chat("b", 1000) }]);
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            store.select_chat(Some("b")).await;
            assert!(unread(&store, "b"));
            store.engage("b");
            settle(&store).await;
            assert!(!unread(&store, "b"));
            store.stop().await;
        }
    }

    mod focus {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn asks_about_the_open_conversation_keeps_the_answer_and_breaks_through_it() {
            let transport = FakeTransport::new(vec![chat("+15550101", 1000)]);
            let mine = Message {
                date_delivered: Some(11),
                delivered_quietly: Some(true),
                ..message("+15550101", "you up", 10, true)
            };
            {
                let mut fake = transport.lock();
                fake.server_info = private_api();
                fake.messages = vec![mine.clone()];
                fake.focus = FocusStatus::Silenced;
            }
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            settle(&store).await;

            assert_eq!(transport.lock().focus_calls, ["+15550101"]);
            assert_eq!(conversation_focus(&store.state(), "+15550101"), FocusStatus::Silenced);

            // The TTL holds: reopening the same thread does not ask again.
            store.select_chat(Some("+15550101")).await;
            settle(&store).await;
            assert_eq!(transport.lock().focus_calls.len(), 1);

            store.notify_silenced("+15550101", &mine.guid).await;
            assert_eq!(transport.lock().notify_calls, std::slice::from_ref(&mine.guid));
            assert_eq!(store.state().messages["+15550101"][0].notified, Some(true));
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn never_asks_when_the_private_api_is_off_and_puts_the_message_back_when_the_notify_fails() {
            let transport = FakeTransport::new(vec![chat("+15550101", 1000)]);
            let mine = Message {
                date_delivered: Some(11),
                delivered_quietly: Some(true),
                ..message("+15550101", "you up", 10, true)
            };
            {
                let mut fake = transport.lock();
                fake.messages = vec![mine.clone()];
                fake.focus = FocusStatus::Silenced;
            }
            let store = started(&transport, StoreOptions { warm_chats: Some(0), ..options() }).await;
            settle(&store).await;
            assert!(transport.lock().focus_calls.is_empty());
            assert_eq!(conversation_focus(&store.state(), "+15550101"), FocusStatus::Unknown);

            transport.lock().notify_failure = Some(TransportError::Network("helper is gone".into()));
            store.notify_silenced("+15550101", &mine.guid).await;
            assert_eq!(store.state().messages["+15550101"][0].notified, None);
            assert_eq!(store.state().error.as_deref(), Some("helper is gone"));
            store.stop().await;
        }
    }

    mod tapbacks {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn counts_what_was_reacted_with_and_not_what_was_taken_back() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().server_info = ServerInfo { api_versions: vec![1, 2], ..private_api() };
            let targets = [message("a", "one", 900, false), message("a", "two", 910, false)];
            transport.lock().messages.extend(targets.clone());
            let saved: Arc<Mutex<HashMap<String, u32>>> = Arc::default();
            let sink = saved.clone();
            let on_change: ReactionCountsCallback = Arc::new(move |counts| *sink.lock() = counts.clone());
            let before = HashMap::from([("🔥".to_owned(), 2)]);
            let store = started(
                &transport,
                StoreOptions { reaction_counts: before, on_reaction_counts_change: Some(on_change), ..options() },
            )
            .await;
            settle(&store).await;
            store.react("a", &targets[0].guid, TapbackKind::Like, ReactOptions::default()).await;
            for remove in [false, true] {
                store
                    .react(
                        "a",
                        &targets[1].guid,
                        TapbackKind::Emoji,
                        ReactOptions { emoji: Some("🔥".into()), remove, part_index: None },
                    )
                    .await;
            }
            settle(&store).await;
            let counts = HashMap::from([("🔥".to_owned(), 3), ("👍".to_owned(), 1)]);
            assert_eq!(*saved.lock(), counts);
            assert_eq!(store.state().reaction_counts, counts);
            store.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_reaction_asked_for_twice_at_once_is_sent_once() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().server_info = private_api();
            let target = message("a", "one", 900, false);
            transport.lock().messages.push(target.clone());
            let store = started(&transport, options()).await;
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while store.state().find_message("a", &target.guid).is_none() {
                assert!(std::time::Instant::now() < deadline, "the message is there");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            for round in 0..200 {
                let together = Arc::new(tokio::sync::Barrier::new(4));
                let asked = (0..4).map(|_| {
                    let (store, together, guid) = (store.clone(), together.clone(), target.guid.clone());
                    tokio::spawn(async move {
                        together.wait().await;
                        let options = ReactOptions { remove: round % 2 == 1, ..ReactOptions::default() };
                        store.react("a", &guid, TapbackKind::Like, options).await;
                    })
                });
                for asked in asked.collect::<Vec<_>>() {
                    asked.await.unwrap();
                }
                assert_eq!(transport.lock().react_calls.len(), round + 1);
            }
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn a_failed_reaction_takes_back_only_itself() {
            let transport = FakeTransport::new(vec![Chat {
                is_group: true,
                participants: vec![handle("x"), handle("y")],
                ..chat("a", 1000)
            }]);
            transport.lock().server_info = private_api();
            let target = message("a", "one", 900, false);
            transport.lock().messages.push(target.clone());
            let store = started(&transport, options()).await;
            settle(&store).await;
            let arrives = |guid: &str, kind: TapbackKind, from_me: bool| {
                let reaction =
                    Reaction { target_guid: target.guid.clone(), kind, emoji: None, removed: false, part: 0 };
                let sender = (!from_me).then(|| handle(guid));
                transport.emit(TransportEvent::Message(Message {
                    guid: guid.into(),
                    reaction: Some(reaction),
                    sender,
                    ..message("a", "", 950, from_me)
                }));
            };
            let now = || {
                store
                    .state()
                    .find_message("a", &target.guid)
                    .unwrap()
                    .tapbacks
                    .iter()
                    .map(|item| (item.kind, item.from_me))
                    .collect::<Vec<_>>()
            };
            store.react("a", &target.guid, TapbackKind::Like, ReactOptions::default()).await;
            {
                let mut fake = transport.lock();
                (fake.action_delay_ms, fake.react_failure) =
                    (500, Some(TransportError::Network("helper is gone".into())));
            }
            let during = |guid: &'static str, kind, from_me| {
                let arrives = &arrives;
                async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    arrives(guid, kind, from_me);
                }
            };

            // Someone else reacts while mine is on its way, both when it goes on and when it comes off.
            tokio::join!(
                store.react("a", &target.guid, TapbackKind::Love, ReactOptions::default()),
                during("x", TapbackKind::Laugh, false)
            );
            assert_eq!(now(), [(TapbackKind::Like, true), (TapbackKind::Laugh, false)]);
            assert_eq!(store.state().error.as_deref(), Some("helper is gone"));
            tokio::join!(
                store.react(
                    "a",
                    &target.guid,
                    TapbackKind::Like,
                    ReactOptions { remove: true, ..ReactOptions::default() }
                ),
                during("y", TapbackKind::Question, false)
            );
            assert_eq!(now(), [(TapbackKind::Like, true), (TapbackKind::Laugh, false), (TapbackKind::Question, false)]);

            // The server has it after all: what it says outlives the answer that got lost.
            tokio::join!(
                store.react("a", &target.guid, TapbackKind::Love, ReactOptions::default()),
                during("mine", TapbackKind::Love, true)
            );
            assert_eq!(now(), [(TapbackKind::Laugh, false), (TapbackKind::Question, false), (TapbackKind::Love, true)]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn nothing_is_sent_for_an_unsent_message_or_without_the_capability() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().server_info = private_api();
            let target = message("a", "one", 900, false);
            transport.lock().messages.push(target.clone());
            let store = started(&transport, options()).await;
            settle(&store).await;
            transport.emit(TransportEvent::Server(info()));
            settle(&store).await;
            store.react("a", &target.guid, TapbackKind::Like, ReactOptions::default()).await;
            transport.emit(TransportEvent::Server(private_api()));
            transport.emit(TransportEvent::Message(Message { date_retracted: Some(960), ..target.clone() }));
            settle(&store).await;
            store.react("a", &target.guid, TapbackKind::Like, ReactOptions::default()).await;
            assert!(transport.lock().react_calls.is_empty());
            assert!(store.state().find_message("a", &target.guid).unwrap().tapbacks.is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn each_part_of_a_message_holds_a_reaction_of_its_own() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            transport.lock().server_info = private_api();
            let target = message("a", "one", 900, false);
            transport.lock().messages.push(target.clone());
            let store = started(&transport, options()).await;
            settle(&store).await;
            let on = |part, remove| ReactOptions { emoji: None, remove, part_index: Some(part) };
            store.react("a", &target.guid, TapbackKind::Love, on(0, false)).await;
            store.react("a", &target.guid, TapbackKind::Love, on(2, false)).await;
            store.react("a", &target.guid, TapbackKind::Love, on(1, true)).await;
            store.react("a", &target.guid, TapbackKind::Love, on(2, true)).await;
            let sent: Vec<_> =
                transport.lock().react_calls.iter().map(|(_, options)| (options.part_index, options.remove)).collect();
            assert_eq!(sent, [(Some(0), false), (Some(2), false), (Some(2), true)]);
            let parts: Vec<u32> =
                store.state().find_message("a", &target.guid).unwrap().tapbacks.iter().map(|item| item.part).collect();
            assert_eq!(parts, [0]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn counts_a_reaction_the_server_sends_twice_once_without_its_handle_as_one() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let target = message("a", "hello", 900, false);
            transport.lock().messages.push(target.clone());
            let store = started(&transport, options()).await;
            settle(&store).await;

            let reaction = Message {
                guid: "reaction-1".into(),
                reaction: Some(Reaction {
                    target_guid: target.guid.clone(),
                    kind: TapbackKind::Emoji,
                    emoji: Some("🔥".into()),
                    removed: false,
                    part: 0,
                }),
                ..message("a", "", 950, false)
            };
            transport.emit(TransportEvent::Message(Message { sender: None, ..reaction.clone() }));
            transport.emit(TransportEvent::Message(Message { sender: Some(handle("a")), ..reaction.clone() }));
            transport.emit(TransportEvent::Message(Message { sender: None, ..reaction }));
            settle(&store).await;

            let tapbacks = store.state().find_message("a", &target.guid).unwrap().tapbacks.clone();
            assert_eq!(
                tapbacks,
                [Tapback {
                    guid: "reaction-1".into(),
                    kind: TapbackKind::Emoji,
                    emoji: Some("🔥".into()),
                    from_me: false,
                    sender: Some(handle("a")),
                    part: 0
                }]
            );
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn keeps_two_people_who_sent_the_same_emoji_apart() {
            let group = Chat { is_group: true, participants: vec![handle("a"), handle("b")], ..chat("g", 1000) };
            let transport = FakeTransport::new(vec![group]);
            let target = message("g", "hello", 900, false);
            transport.lock().messages.push(target.clone());
            let store = started(&transport, options()).await;
            settle(&store).await;

            let detail = Reaction {
                target_guid: target.guid.clone(),
                kind: TapbackKind::Love,
                emoji: None,
                removed: false,
                part: 0,
            };
            let reaction = |guid: &str, date: Millis, sender: Option<&str>, removed: bool| Message {
                guid: guid.into(),
                reaction: Some(Reaction { removed, ..detail.clone() }),
                sender: sender.map(handle),
                ..message("g", "", date, false)
            };
            transport.emit(TransportEvent::Message(reaction("reaction-a", 950, Some("a"), false)));
            transport.emit(TransportEvent::Message(reaction("reaction-b", 960, Some("b"), false)));
            transport.emit(TransportEvent::Message(reaction("reaction-c", 970, None, false)));
            transport.emit(TransportEvent::Message(reaction("reaction-d", 980, Some("b"), true)));
            settle(&store).await;

            let guids: Vec<String> = store
                .state()
                .find_message("g", &target.guid)
                .unwrap()
                .tapbacks
                .iter()
                .map(|item| item.guid.clone())
                .collect();
            assert_eq!(guids, ["reaction-a", "reaction-c"]);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn folds_a_reaction_that_arrived_before_its_target() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            let target = message("a", "late", 900, false);
            let early = Message {
                guid: "reaction-early".into(),
                reaction: Some(Reaction {
                    target_guid: target.guid.clone(),
                    kind: TapbackKind::Like,
                    emoji: None,
                    removed: false,
                    part: 0,
                }),
                ..message("a", "", 950, false)
            };
            transport.emit(TransportEvent::Message(early));
            transport.emit(TransportEvent::Message(target.clone()));
            settle(&store).await;
            let tapbacks = store.state().find_message("a", &target.guid).unwrap().tapbacks.clone();
            assert_eq!(tapbacks.len(), 1);
            assert_eq!(tapbacks[0].sender, Some(handle("a")));
            store.stop().await;
        }
    }

    mod scheduled {
        use super::*;

        fn schedule(id: &str, send_at: Millis) -> ScheduledMessage {
            ScheduledMessage { id: id.into(), chat_guid: "chat-1".into(), text: "later".into(), send_at }
        }

        #[tokio::test(start_paused = true)]
        async fn start_refreshes_the_scheduled_list_from_the_transport() {
            let transport = FakeTransport::new(vec![chat("chat-1", 1000)]);
            transport.lock().scheduled = vec![schedule("sched-a", now_ms() + 3_600_000)];
            let store = started(&transport, options()).await;
            assert_eq!(store.state().scheduled, transport.lock().scheduled);
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn schedule_send_clears_the_draft_reply_and_edit_state() {
            let transport = FakeTransport::new(vec![chat("chat-1", 1000)]);
            let store = started(&transport, options()).await;
            store.set_draft("chat-1", "see you then");
            store.set_replying_to("chat-1", Some("msg-1"));
            store.schedule_send("chat-1", "see you then", now_ms() + 3_600_000).await;
            {
                let state = store.state();
                assert_eq!(state.drafts.get("chat-1").map(String::as_str), Some(""));
                assert!(!state.replying_to.contains_key("chat-1"));
                assert!(!state.editing.contains_key("chat-1"));
                assert_eq!(state.scheduled.len(), 1);
                assert_eq!(state.scheduled[0].text, "see you then");
            }
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn schedule_send_ignores_whitespace() {
            let transport = FakeTransport::new(vec![chat("chat-1", 1000)]);
            let store = started(&transport, options()).await;
            store.schedule_send("chat-1", "   ", now_ms() + 3_600_000).await;
            assert!(store.state().scheduled.is_empty());
            store.stop().await;
        }

        #[tokio::test(start_paused = true)]
        async fn cancel_removes_and_restores_when_the_transport_fails() {
            let transport = FakeTransport::new(vec![chat("chat-1", 1000)]);
            let store = started(&transport, options()).await;
            store.schedule_send("chat-1", "later", now_ms() + 3_600_000).await;
            let id = store.state().scheduled[0].id.clone();
            store.cancel_scheduled(&id).await;
            assert!(store.state().scheduled.is_empty());

            store.schedule_send("chat-1", "later", now_ms() + 3_600_000).await;
            let id = store.state().scheduled[0].id.clone();
            transport.lock().cancel_failure = Some(TransportError::Network("offline".into()));
            store.cancel_scheduled(&id).await;
            assert_eq!(store.state().scheduled.len(), 1);
            assert_eq!(store.state().error.as_deref(), Some("offline"));
            store.stop().await;
        }
    }

    mod gif_favorites {
        use super::*;

        #[tokio::test(start_paused = true)]
        async fn favorites_a_gif_and_lists_it_newest_first_then_unfavorites_it_with_a_tombstone() {
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = started(&transport, options()).await;
            store.toggle_gif_favorite(&gif("one"));
            tokio::time::sleep(Duration::from_millis(1)).await;
            store.toggle_gif_favorite(&gif("two"));
            let ids = |store: &MessagesStore| {
                favorite_gifs(&store.state().gif_favorites).into_iter().map(|gif| gif.id).collect::<Vec<_>>()
            };
            assert_eq!(ids(&store), ["two", "one"]);

            store.toggle_gif_favorite(&gif("one"));
            assert_eq!(ids(&store), ["two"]);
            assert!(store.state().gif_favorites["one"].removed);
            store.stop().await;
        }
    }

    /// A stand-in for `@messages/mac-agent`: answers `/prefs`, `/findmy/friends`
    /// and `/findmy/stream` over plain HTTP/1.1 and records what it was sent.
    struct AgentMock {
        config: AgentConfig,
        requests: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
        /// The `Authorization` of each of them.
        tokens: Arc<Mutex<Vec<String>>>,
        next_prefs: Arc<Mutex<VecDeque<serde_json::Value>>>,
    }

    impl AgentMock {
        async fn start(
            prefs: serde_json::Value,
            friends: serde_json::Value,
            stream: Option<serde_json::Value>,
        ) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let requests: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::default();
            let next_prefs: Arc<Mutex<VecDeque<serde_json::Value>>> = Arc::default();
            let tokens: Arc<Mutex<Vec<String>>> = Arc::default();
            let (log, queue, seen) = (requests.clone(), next_prefs.clone(), tokens.clone());
            tokio::spawn(async move {
                while let Ok((mut socket, _)) = listener.accept().await {
                    let (log, queue, prefs, friends, stream) =
                        (log.clone(), queue.clone(), prefs.clone(), friends.clone(), stream.clone());
                    let seen = seen.clone();
                    tokio::spawn(async move {
                        let mut buffer = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let header_end = loop {
                            let Ok(read) = socket.read(&mut chunk).await else { return };
                            if read == 0 {
                                return;
                            }
                            buffer.extend_from_slice(&chunk[..read]);
                            if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                                break end + 4;
                            }
                        };
                        let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|value| value.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        while buffer.len() < header_end + length {
                            let Ok(read) = socket.read(&mut chunk).await else { return };
                            if read == 0 {
                                break;
                            }
                            buffer.extend_from_slice(&chunk[..read]);
                        }
                        let path =
                            head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_owned();
                        let body = serde_json::from_slice(&buffer[header_end..]).unwrap_or(serde_json::Value::Null);
                        let token = head.lines().find_map(|line| {
                            line.to_ascii_lowercase().strip_prefix("authorization: bearer ").map(str::to_owned)
                        });
                        seen.lock().push(token.unwrap_or_default());
                        log.lock().push((path.clone(), body));
                        if path.ends_with("/findmy/stream") {
                            let Some(snapshot) = stream else {
                                let _ = socket
                                    .write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    )
                                    .await;
                                return;
                            };
                            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n").await;
                            let _ = socket.write_all(format!("data: {snapshot}\n\n").as_bytes()).await;
                            let _ = socket.flush().await;
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            return;
                        }
                        let answer = if path.ends_with("/prefs") {
                            queue.lock().pop_front().unwrap_or(prefs)
                        } else if path.ends_with("/findmy/friends") {
                            serde_json::json!({ "friends": friends, "updatedAt": 0 })
                        } else {
                            serde_json::json!({})
                        };
                        let text = answer.to_string();
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                            text.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self { config: AgentConfig { url, token: "tok".into() }, requests, tokens, next_prefs }
        }

        fn prefs_bodies(&self) -> Vec<serde_json::Value> {
            self.requests
                .lock()
                .iter()
                .filter(|(path, _)| path.ends_with("/prefs"))
                .map(|(_, body)| body.clone())
                .collect()
        }

        fn answer_next_prefs(&self, answer: serde_json::Value) {
            self.next_prefs.lock().push_back(answer);
        }
    }

    fn no_pins() -> serde_json::Value {
        serde_json::json!({ "chats": {}, "gifs": {}, "macPinned": [], "macPinnedAt": null })
    }

    async fn with_agent(transport: &Arc<FakeTransport>, agent: &AgentMock) -> MessagesStore {
        let store =
            started(transport, StoreOptions { warm_chats: Some(0), agent: Some(agent.config.clone()), ..options() })
                .await;
        // The syncs `start` and the connection spawned have answered before a test queues its own answer.
        tokio::time::sleep(Duration::from_millis(300)).await;
        store
    }

    mod agent {
        use super::*;

        #[tokio::test]
        async fn leaves_a_chat_pinned_in_messages_app_pinned_while_it_is_typed_in_and_still_unpins_on_request() {
            let agent = AgentMock::start(
                serde_json::json!({ "chats": {}, "gifs": {}, "macPinned": ["a"], "macPinnedAt": 100 }),
                serde_json::json!([]),
                None,
            )
            .await;
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = with_agent(&transport, &agent).await;
            wait_for("the Mac pin", || store.state().chats[0].pinned).await;

            store.set_draft("a", "on my way");
            tokio::time::sleep(Duration::from_millis(2300)).await;
            assert!(store.state().chats[0].pinned);

            store.toggle_pin("a");
            assert!(!store.state().chats[0].pinned);
            store.stop().await;
        }

        #[tokio::test]
        async fn another_token_goes_to_the_agent_and_leaves_the_connection_and_the_outbox_alone() {
            let friends =
                |latitude: f64| serde_json::json!({ "friends": [friend(latitude)], "devices": null, "updatedAt": 5 });
            let agent = AgentMock::start(no_pins(), serde_json::json!([]), Some(friends(28.1))).await;
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = with_agent(&transport, &agent).await;
            transport.lock().send_failures = VecDeque::from([Failure::Network]);
            store.send("a", "under way", None);
            store.set_details_open(true);
            wait_for("a location", || !store.state().locations.is_empty()).await;
            assert!(agent.tokens.lock().iter().all(|token| token == "tok"));

            agent.requests.lock().clear();
            agent.tokens.lock().clear();
            store.set_agent(Some(agent.config.clone()));
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(agent.requests.lock().is_empty(), "the same agent");

            store.set_agent(Some(AgentConfig { token: "next".into(), ..agent.config.clone() }));
            assert!(store.state().locations.is_empty());
            wait_for("the location again", || !store.state().locations.is_empty()).await;
            wait_for("the prefs", || !agent.prefs_bodies().is_empty()).await;
            assert!(agent.tokens.lock().iter().all(|token| token == "next"));
            assert_eq!((transport.lock().connect_attempts, store.pending_sends()), (1, 1));
            assert_eq!(transport.lock().send_calls, ["under way"]);

            store.set_agent(None);
            assert_eq!(store.state().find_my, FindMyState::Off);
            assert!(store.agent().is_none());
            store.stop().await;
        }

        #[tokio::test]
        async fn debounces_a_local_edit_2s_before_syncing_and_clears_the_synced_draft_once_the_message_sends() {
            let agent = AgentMock::start(no_pins(), serde_json::json!([]), None).await;
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = with_agent(&transport, &agent).await;
            agent.requests.lock().clear();

            store.set_draft("a", "hey there");
            tokio::time::sleep(Duration::from_millis(1500)).await;
            assert!(agent.prefs_bodies().is_empty());
            wait_for("the draft sync", || agent.prefs_bodies().len() == 1).await;
            assert_eq!(agent.prefs_bodies()[0]["chats"]["a"]["draft"], "hey there");

            store.send("a", "hey there", None);
            wait_for("the cleared draft", || {
                agent.prefs_bodies().last().is_some_and(|body| body["chats"]["a"]["draft"] == "")
            })
            .await;
            store.stop().await;
        }

        #[tokio::test]
        async fn puts_a_newer_remote_draft_into_the_composer_when_the_local_box_is_empty() {
            let agent = AgentMock::start(no_pins(), serde_json::json!([]), None).await;
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = with_agent(&transport, &agent).await;
            agent.answer_next_prefs(serde_json::json!({ "chats": { "a": { "draft": "from my phone", "updatedAt": now_ms() } }, "macPinned": [], "macPinnedAt": null }));
            store.sync_prefs().await;
            assert_eq!(store.state().drafts.get("a").map(String::as_str), Some("from my phone"));
            store.stop().await;
        }

        #[tokio::test]
        async fn never_lets_a_stale_remote_draft_that_arrives_late_overwrite_text_typed_more_recently() {
            let agent = AgentMock::start(no_pins(), serde_json::json!([]), None).await;
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = with_agent(&transport, &agent).await;
            let edited_at = now_ms();
            store.set_draft("a", "local text");
            agent.answer_next_prefs(
                serde_json::json!({ "chats": { "a": { "draft": "their text", "updatedAt": edited_at - 1000 } }, "macPinned": [], "macPinnedAt": null }),
            );
            store.sync_prefs().await;
            assert_eq!(store.state().drafts.get("a").map(String::as_str), Some("local text"));
            store.stop().await;
        }

        #[tokio::test]
        async fn syncs_gif_favorites_through_the_agent_and_merges_a_newer_remote_entry_in() {
            let agent = AgentMock::start(no_pins(), serde_json::json!([]), None).await;
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = with_agent(&transport, &agent).await;
            store.toggle_gif_favorite(&gif("one"));
            wait_for("the favorite sync", || {
                agent.prefs_bodies().last().is_some_and(|body| body["gifs"]["one"]["gif"]["id"] == "one")
            })
            .await;
            tokio::time::sleep(Duration::from_millis(100)).await;

            agent.answer_next_prefs(serde_json::json!({
                "chats": {}, "macPinned": [], "macPinnedAt": null,
                "gifs": { "two": { "gif": serde_json::to_value(gif("two")).unwrap(), "updatedAt": now_ms() + 1000 } },
            }));
            store.sync_prefs().await;
            let ids: Vec<String> = favorite_gifs(&store.state().gif_favorites).into_iter().map(|gif| gif.id).collect();
            assert_eq!(ids, ["two", "one"]);
            store.stop().await;
        }

        #[tokio::test]
        async fn never_lets_a_stale_remote_favorite_overwrite_a_newer_local_unfavorite() {
            let agent = AgentMock::start(no_pins(), serde_json::json!([]), None).await;
            let transport = FakeTransport::new(vec![chat("a", 1000)]);
            let store = with_agent(&transport, &agent).await;
            store.toggle_gif_favorite(&gif("one"));
            store.toggle_gif_favorite(&gif("one"));
            tokio::time::sleep(Duration::from_millis(200)).await;
            let local = store.state().gif_favorites["one"].updated_at;

            agent.answer_next_prefs(serde_json::json!({
                "chats": {}, "macPinned": [], "macPinnedAt": null,
                "gifs": { "one": { "gif": serde_json::to_value(gif("one")).unwrap(), "updatedAt": local - 500 } },
            }));
            store.sync_prefs().await;
            let entry = store.state().gif_favorites["one"].clone();
            assert!(entry.removed);
            assert_eq!(entry.updated_at, local);
            store.stop().await;
        }

        fn friend(latitude: f64) -> serde_json::Value {
            serde_json::json!({ "id": "f1", "addresses": ["+34600111222"], "latitude": latitude, "longitude": -15.4, "timestamp": 1, "isSharing": true })
        }

        #[tokio::test]
        async fn takes_a_pushed_location_while_the_details_panel_is_open_without_waiting_for_the_poll() {
            let agent = AgentMock::start(
                no_pins(),
                serde_json::json!([]),
                Some(serde_json::json!({ "friends": [friend(28.1)], "devices": null, "updatedAt": 5 })),
            )
            .await;
            let transport = FakeTransport::new(vec![chat("+34600111222", 1000)]);
            let store = with_agent(&transport, &agent).await;

            store.set_details_open(true);
            wait_for("the pushed location", || {
                store.state().locations.get("600111222").is_some_and(|friend| friend.latitude == 28.1)
            })
            .await;
            assert_eq!(store.state().find_my, FindMyState::Ok);
            store.set_details_open(false);
            store.stop().await;
        }

        #[tokio::test]
        async fn leaves_the_last_known_locations_alone_when_a_snapshot_carries_no_friends() {
            let agent = AgentMock::start(
                no_pins(),
                serde_json::json!([friend(28.9)]),
                Some(serde_json::json!({ "friends": null, "devices": [], "updatedAt": 5 })),
            )
            .await;
            let transport = FakeTransport::new(vec![chat("+34600111222", 1000)]);
            let store = with_agent(&transport, &agent).await;
            wait_for("the polled location", || {
                store.state().locations.get("600111222").is_some_and(|friend| friend.latitude == 28.9)
            })
            .await;

            store.set_details_open(true);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(store.state().locations["600111222"].latitude, 28.9);
            store.set_details_open(false);
            store.stop().await;
        }
    }

    mod demo {
        use super::*;
        use crate::conversations::conversation_chats;
        use crate::demo::DemoTransport;

        #[tokio::test(start_paused = true)]
        async fn runs_on_the_fixtures_and_answers_a_send() {
            let store = MessagesStore::new(
                Arc::new(DemoTransport::new()),
                StoreOptions::default(),
                tokio::runtime::Handle::current(),
            );
            store.start().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(store.state().status, ConnectionStatus::Online);
            assert_eq!(
                store.state().selected_chat.as_deref(),
                Some("iMessage;+;chat550193847261"),
                "the pinned chat leads the list"
            );
            assert_eq!(conversation_chats(&store.state()).len(), 10);
            store.send("iMessage;-;+14155550134", "on my way", None);
            tokio::time::sleep(Duration::from_millis(4000)).await;
            let rows = texts(&store, "iMessage;-;+14155550134");
            let sent = rows.iter().position(|text| text == "on my way").unwrap();
            assert_eq!(rows[sent + 1], "ha, deal");
            {
                let state = store.state();
                let mine = state.messages["iMessage;-;+14155550134"]
                    .iter()
                    .find(|message| message.text == "on my way")
                    .unwrap();
                assert!(mine.date_read.is_some() && !mine.guid.starts_with("temp-"));
            }
            store.stop().await;
        }
    }

    /// Read-only run of a whole store against the server in
    /// `~/.config/messages/config.json`: pages the threads, checks each one
    /// against the server, then forgets the newest rows and lets a pass bring
    /// them back. `MESSAGES_LIVE_CACHE` starts it from a copy of that cache
    /// directory. Prints counts only.
    /// `cargo test -p messages-core live_store -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore]
    async fn live_store() {
        use crate::bluebubbles::{BlueBubblesOptions, BlueBubblesTransport};

        async fn missing(store: &MessagesStore, transport: &BlueBubblesTransport) -> (usize, usize) {
            let paged: Vec<String> = store.state().reach.keys().cloned().collect();
            let (mut seen, mut missing) = (0, 0);
            for chat_guid in &paged {
                let page = transport
                    .load_messages(chat_guid, LoadMessagesOptions { limit: 50, before: None, offset: 0 })
                    .await
                    .unwrap();
                let state = store.state();
                for item in page.items.iter().filter(|item| item.reaction.is_none()) {
                    seen += 1;
                    missing += usize::from(state.find_message(chat_guid, &item.guid).is_none());
                }
            }
            (seen, missing)
        }

        /// `start` without the socket, which the relay refuses.
        async fn launch(store: &MessagesStore) {
            let from_cache = store.restore().await;
            store.spawn_event_loop();
            let info = store.transport().server_info().await.unwrap();
            store.learn_server(|_| Some(info));
            store.handle(TransportEvent::Connection { status: ConnectionStatus::Online, error: None });
            store.catch_up(from_cache, 0).await;
        }

        fn guids_in(cached: &CachedState) -> HashSet<String> {
            let last = cached.chats.iter().filter_map(|chat| chat.last_message.as_ref());
            cached.messages.values().flatten().map(|row| &**row).chain(last).map(|row| row.guid.clone()).collect()
        }

        /// How many messages were announced, how many of them are older than `since`, and how many were `known`.
        fn news(
            events: &mut broadcast::Receiver<StoreEvent>,
            since: Millis,
            known: &HashSet<String>,
        ) -> (usize, usize, usize) {
            let (mut announced, mut old, mut again) = (0, 0, 0);
            loop {
                match events.try_recv() {
                    Ok(StoreEvent::Incoming(news)) => {
                        announced += 1;
                        old += usize::from(news.message.date < since);
                        again += usize::from(known.contains(&news.message.guid));
                    }
                    Ok(_) => {}
                    Err(broadcast::error::TryRecvError::Empty) => return (announced, old, again),
                    Err(error) => panic!("the count is not complete: {error}"),
                }
            }
        }

        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| dirs::home_dir().unwrap().join(".config"));
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(config_dir.join("messages/config.json")).unwrap()).unwrap();
        let dir = crate::dedupe::tests::TestDir::new("live-store");
        let mut known: HashSet<String> = HashSet::new();
        if let Some(cache) = std::env::var_os("MESSAGES_LIVE_CACHE") {
            std::fs::create_dir_all(dir.join("cache")).unwrap();
            // Without its outbox: that would reach real people.
            let mut state: serde_json::Value =
                serde_json::from_slice(&std::fs::read(PathBuf::from(cache).join("state.json")).unwrap()).unwrap();
            state["outbox"] = serde_json::json!([]);
            let state: CachedState = serde_json::from_value(state).unwrap();
            known = guids_in(&state);
            println!("{} messages in the cache it starts from", known.len());
            let state = serde_json::to_value(state).unwrap();
            std::fs::write(dir.join("cache/state.json"), state.to_string()).unwrap();
        }
        let server = crate::testing::read_only(config["server"]["url"].as_str().unwrap()).await;
        let transport = Arc::new(BlueBubblesTransport::new(
            BlueBubblesOptions {
                url: server.url.clone(),
                password: config["server"]["password"].as_str().unwrap().into(),
                attachments_dir: dir.join("attachments"),
            },
            reqwest::Client::new(),
        ));
        let options = StoreOptions {
            cache: Some(Arc::new(StateCache::new(&dir.join("cache")))),
            warm_chats: Some(0),
            ..options()
        };
        let store = MessagesStore::new(transport.clone(), options, tokio::runtime::Handle::current());
        let mut events = store.events();
        let launched_at = now_ms();
        let began = std::time::Instant::now();
        launch(&store).await;
        store.reconcile().await;
        store.sync_events().await;
        println!(
            "started in {:?}: {} chats, {} contacts, {} threads paged",
            began.elapsed(),
            store.state().chats.len(),
            store.state().contacts.len(),
            store.state().reach.len()
        );

        // Without this nothing could ever be sent to this Mac.
        let marks = store.inner.marks(&store.state());
        assert!(marks.is_some());
        assert!(store.looks_the_same(marks.as_ref()).await.is_ok());

        let guids: Vec<String> = store.state().chats.iter().map(|chat| chat.guid.clone()).collect();
        futures_util::stream::iter(&guids).for_each_concurrent(4, |guid| store.load_older(guid, true)).await;
        {
            let state = store.state();
            let handles: HashMap<&str, bool> = state
                .chats
                .iter()
                .flat_map(|chat| &chat.participants)
                .map(|handle| (handle.address.as_str(), handle.name.is_some()))
                .collect();
            println!("{} of {} people have a name", handles.values().filter(|named| **named).count(), handles.len());
            println!(
                "{} messages wait for their attachment",
                state.messages.values().flatten().filter(|row| row.attachment_pending).count()
            );
        }
        store.reconcile().await;
        // What came in during the run is news, and so is what a cached launch missed by a moment.
        let news_since =
            if std::env::var_os("MESSAGES_LIVE_CACHE").is_some() { launched_at - NEWS_MS } else { launched_at };
        let (announced, old, again) = news(&mut events, news_since, &known);
        println!("announced on launch: {announced}, {old} of them from before it, {again} of them cached");
        assert_eq!((old, again), (0, 0));
        let (seen, lost) = missing(&store, &transport).await;
        println!("{seen} messages on the newest pages, {lost} missing here");
        assert_eq!(lost, 0);

        let cursor = store.state().cursor.clone().unwrap();
        let rewound = cursor.row - 300;
        let recent: HashSet<String> = transport
            .load_rows(rewound, cursor.row)
            .await
            .unwrap()
            .into_iter()
            .map(|stored| stored.message.guid)
            .collect();
        let before: usize = store.state().messages.values().map(Vec::len).sum();
        {
            let mut state = store.inner.state.write();
            state.messages.values_mut().for_each(|list| list.retain(|item| !recent.contains(&item.guid)));
            state.cursor = Some(RowCursor { row: rewound, guid: None });
        }
        let after: usize = store.state().messages.values().map(Vec::len).sum();
        let began = std::time::Instant::now();
        store.reconcile().await;
        let (_, lost) = missing(&store, &transport).await;
        println!(
            "forgot {} messages, one pass took {:?}, {lost} missing afterwards, cursor {}",
            before - after,
            began.elapsed(),
            store.state().cursor.as_ref().unwrap().row - cursor.row
        );
        assert_eq!(lost, 0);
        assert_eq!(store.state().connection_error, None);
        store.stop().await;

        let cache = Arc::new(StateCache::new(&dir.join("cache")));
        let known = guids_in(&cache.load().await.unwrap().unwrap());
        let options = StoreOptions { cache: Some(cache), warm_chats: Some(0), ..self::options() };
        let store = MessagesStore::new(transport.clone(), options, tokio::runtime::Handle::current());
        let mut events = store.events();
        let relaunched_at = now_ms();
        launch(&store).await;
        store.reconcile().await;
        store.sync_events().await;
        let (announced, old, again) = news(&mut events, relaunched_at - NEWS_MS, &known);
        println!(
            "launched again with {} messages in the cache: {announced} announced, {old} of them old, {again} of them cached",
            known.len()
        );
        assert_eq!((old, again), (0, 0));
        let (seen, lost) = missing(&store, &transport).await;
        println!("{seen} messages on the newest pages, {lost} missing here");
        assert_eq!(lost, 0);
        store.stop().await;

        let mut asked: std::collections::BTreeMap<String, usize> = Default::default();
        for request in server.requests.lock().iter() {
            let kind = if request.reads() {
                request.method.clone()
            } else {
                format!("{} {} REFUSED", request.method, request.path())
            };
            *asked.entry(kind).or_default() += 1;
        }
        println!("requests: {asked:?}");
        assert!(server.requests.lock().iter().all(|request| request.reads()));
    }
}
