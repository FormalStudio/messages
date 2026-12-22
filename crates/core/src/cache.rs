//! The last known chats and threads on disk, so the window paints before
//! the server answers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::model::{Chat, Contact, Message, Millis, ServerIdentity};
use crate::store::AppState;
use crate::transport::RowCursor;

const VERSION: u32 = 2;
const MESSAGES_PER_CHAT: usize = 100;
const SAVE_DELAY: Duration = Duration::from_millis(2000);

/// Same shape and file (`<cache_dir>/state.json`) already on disk from
/// earlier installs. Rows are the store's own `Arc`s, so taking a snapshot
/// copies pointers, not messages.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedState {
    /// `VERSION`, or 1 for one whose messages do not say which attachments are still to come.
    pub version: u32,
    /// When the last pass over the server that completed began.
    #[serde(default)]
    pub synced_at: Millis,
    /// How far into the server's message table these rows reach. A cache
    /// without it has its threads paged again.
    #[serde(default)]
    pub cursor: Option<RowCursor>,
    #[serde(default)]
    pub selected_chat: Option<String>,
    pub chats: Vec<Arc<Chat>>,
    #[serde(default)]
    pub messages: HashMap<String, Vec<Arc<Message>>>,
    #[serde(default)]
    pub contacts: Arc<Vec<Contact>>,
    /// Sends that had not reached the server when the snapshot was taken.
    #[serde(default)]
    pub(crate) outbox: Vec<crate::store::OutboxItem>,
    /// Chats deleted here while the server has not agreed yet. They are not among `chats`.
    #[serde(default)]
    pub(crate) deleting: Vec<crate::store::PendingDeletion>,
    /// Chats read here and the newest message date that read covered.
    #[serde(default)]
    pub read_at: HashMap<String, Millis>,
    /// The Mac and account last talked to.
    #[serde(default)]
    pub account: Option<ServerIdentity>,
    /// Messages announced last, which are not all among the rows.
    #[serde(default)]
    pub announced: Vec<String>,
}

pub type Snapshot = Box<dyn FnOnce() -> CachedState + Send>;

struct Shared {
    file: PathBuf,
    temp: PathBuf,
    pending: Mutex<Option<Snapshot>>,
    /// A write is coming up. It takes whatever is pending by then.
    timer: AtomicBool,
    /// Held for the length of a write, so `flush` can wait out one in flight. The write
    /// itself holds it: dropping the future that asked for one does not stop it.
    writing: Arc<tokio::sync::Mutex<()>>,
    closed: AtomicBool,
}

/// Writes are debounced (2 s, snapshot taken when the timer fires) and atomic
/// (a per-instance temp file, then rename). Serialization and I/O run on the
/// runtime's blocking pool, never on the caller.
pub struct StateCache {
    shared: Arc<Shared>,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

impl StateCache {
    pub fn new(cache_dir: &Path) -> Self {
        let file = cache_dir.join("state.json");
        // A reconnect builds a new store, and its cache, beside the old one; two
        // of them writing the same temp file lose a snapshot to a failed rename.
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        let temp = cache_dir.join(format!("state.json.{}-{n}.tmp", std::process::id()));
        Self {
            shared: Arc::new(Shared {
                file,
                temp,
                pending: Mutex::new(None),
                timer: AtomicBool::new(false),
                writing: Arc::default(),
                closed: AtomicBool::new(false),
            }),
        }
    }

    pub fn file(&self) -> &Path {
        &self.shared.file
    }

    /// None when missing, unparsable or the wrong version. A null attachment mime reads back as UNKNOWN_MIME.
    pub async fn load(&self) -> Option<CachedState> {
        let file = self.shared.file.clone();
        let bytes = match tokio::fs::read(&file).await {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!("cache: ignoring {}: {error}", file.display());
                return None;
            }
        };
        let parsed = tokio::task::spawn_blocking(move || serde_json::from_slice::<CachedState>(&bytes)).await.ok()?;
        match parsed {
            Ok(state) if state.version == VERSION => Some(state),
            // Without a cursor the threads are paged again, and what waits to be sent stays.
            Ok(state) if state.version == 1 => Some(CachedState { cursor: None, ..state }),
            Ok(_) => None,
            Err(error) => {
                tracing::warn!("cache: ignoring {}: {error}", file.display());
                None
            }
        }
    }

    /// Schedules a write. `snapshot` runs when the timer fires, not now.
    /// Must be called inside the runtime's context (`Handle::enter`).
    pub fn schedule(&self, snapshot: Snapshot) {
        *self.shared.pending.lock() = Some(snapshot);
        if self.shared.timer.swap(true, Ordering::SeqCst) {
            return;
        }
        let shared = self.shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(SAVE_DELAY).await;
            shared.timer.store(false, Ordering::SeqCst);
            flush(&shared).await;
        });
    }

    /// Writes `snapshot` through to the disk and says whether that worked. Taken
    /// once it is its turn, so nothing written before it is newer.
    pub async fn save(&self, snapshot: Snapshot) -> std::io::Result<()> {
        write_out(&self.shared, snapshot, true).await
    }

    /// Keeps every write waiting, as a slow disk does.
    #[cfg(test)]
    pub(crate) async fn hold(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.shared.writing.clone().lock_owned().await
    }

    /// Writes anything pending and waits for an in-flight write.
    pub async fn flush(&self) {
        flush(&self.shared).await;
    }

    /// The last write. The file is the next store's from here on, so whatever still
    /// comes in for this one is refused.
    pub async fn close(&self) {
        self.flush().await;
        let _writing = self.shared.writing.lock().await;
        self.shared.closed.store(true, Ordering::SeqCst);
    }
}

async fn flush(shared: &Arc<Shared>) {
    let snapshot = shared.pending.lock().take();
    let Some(snapshot) = snapshot else {
        drop(shared.writing.lock().await);
        return;
    };
    if let Err(error) = write_out(shared, snapshot, false).await {
        tracing::warn!("cache: {error}");
    }
}

/// A write with sends or deletions in it always waits for the disk: a rename that lands before the
/// data does would leave an empty file after a power cut.
async fn write_out(shared: &Shared, snapshot: Snapshot, sync: bool) -> std::io::Result<()> {
    let writing = shared.writing.clone().lock_owned().await;
    if shared.closed.load(Ordering::SeqCst) {
        return Err(std::io::Error::other("the cache is closed"));
    }
    let state = snapshot();
    let file = shared.file.clone();
    let temp = shared.temp.clone();
    let sync = sync || !state.outbox.is_empty() || !state.deleting.is_empty();
    let write = move || {
        let _writing = writing;
        write(&file, &temp, &state, sync)
    };
    tokio::task::spawn_blocking(write).await.map_err(std::io::Error::other)?
}

/// `sync` waits for the disk itself, file and rename both.
fn write(file: &Path, temp: &Path, state: &CachedState, sync: bool) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = file.parent() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
    }
    let bytes = serde_json::to_vec(state).map_err(std::io::Error::other)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(temp)?;
    out.write_all(&bytes)?;
    if sync {
        out.sync_all()?;
    }
    drop(out);
    std::fs::rename(temp, file)?;
    #[cfg(unix)]
    if let Some(dir) = file.parent().filter(|_| sync) {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Keeps the last 100 settled messages per paged chat, without gaps between them
/// (rows of any other came off the socket one by one); sends still in flight travel
/// in `outbox` instead, so they come back as queued rows and not as ghosts.
pub(crate) fn snapshot_for_cache(state: &AppState, outbox: Vec<crate::store::OutboxItem>, read_at: HashMap<String, Millis>) -> CachedState {
    let mut messages = HashMap::with_capacity(state.messages.len());
    for (guid, list) in &state.messages {
        let Some(reach) = state.reach.get(guid) else { continue };
        let settled: Vec<Arc<Message>> = list
            .iter()
            .filter(|message| !message.local() && reach.holds(message.date))
            .cloned()
            .collect();
        if settled.is_empty() {
            continue;
        }
        let start = settled.len().saturating_sub(MESSAGES_PER_CHAT);
        messages.insert(guid.clone(), settled[start..].to_vec());
    }
    CachedState {
        version: VERSION,
        synced_at: state.last_sync_at,
        cursor: state.cursor.clone(),
        selected_chat: state.selected_chat.clone(),
        chats: state.chats.clone(),
        messages,
        contacts: state.contacts.clone(),
        outbox,
        deleting: Vec::new(),
        read_at,
        account: None,
        announced: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Attachment, Service, UNKNOWN_MIME};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("messages-cache-{name}-{}-{}", std::process::id(), fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    use crate::store::Reach;

    fn message(chat: &str, guid: &str, date: Millis) -> Message {
        Message { guid: guid.into(), chat_guid: chat.into(), text: format!("text {guid}"), date, ..Message::default() }
    }

    #[tokio::test]
    async fn repairs_an_attachment_an_older_build_cached_with_no_mime() {
        let dir = temp_dir("mime");
        let json = serde_json::json!({
            "version": 1,
            "syncedAt": 1,
            "selectedChat": "a",
            "chats": [{ "guid": "a", "identifier": "a", "service": "iMessage", "isGroup": false, "participants": [], "pinned": false, "muted": false, "archived": false, "unread": false, "lastActivity": 1 }],
            "contacts": [],
            "messages": { "a": [{ "guid": "m1", "chatGuid": "a", "text": "Your bill is ready", "fromMe": false, "date": 1, "service": "iMessage", "tapbacks": [], "isAudio": false,
                "attachments": [{ "guid": "brand-logo", "name": "BrandLogoImage", "mime": null, "bytes": 40150, "isSticker": false, "hidden": false }] }] }
        });
        std::fs::write(dir.join("state.json"), serde_json::to_vec(&json).unwrap()).unwrap();
        let loaded = StateCache::new(&dir).load().await.unwrap();
        assert_eq!(loaded.messages["a"][0].attachments[0].mime, UNKNOWN_MIME);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn ignores_a_missing_corrupt_or_foreign_file() {
        let dir = temp_dir("corrupt");
        let cache = StateCache::new(&dir);
        assert!(cache.load().await.is_none());
        std::fs::write(cache.file(), b"{ not json").unwrap();
        assert!(cache.load().await.is_none());
        std::fs::write(cache.file(), br#"{"version":3,"chats":[]}"#).unwrap();
        assert!(cache.load().await.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test(start_paused = true)]
    async fn debounces_writes_and_flushes_what_is_pending() {
        let dir = temp_dir("debounce");
        let cache = StateCache::new(&dir);
        let snapshot = |n: i64| -> Snapshot {
            Box::new(move || CachedState { version: VERSION, synced_at: n, cursor: None, selected_chat: None, chats: vec![], messages: HashMap::new(), contacts: Arc::new(vec![]), outbox: vec![], deleting: vec![], read_at: HashMap::new(), account: None, announced: vec![] })
        };
        cache.schedule(snapshot(1));
        cache.schedule(snapshot(2));
        assert!(!cache.file().exists());
        tokio::time::sleep(Duration::from_millis(2100)).await;
        // The write itself runs on the blocking pool; flush waits it out.
        cache.flush().await;
        assert_eq!(cache.load().await.unwrap().synced_at, 2);
        cache.schedule(snapshot(3));
        cache.flush().await;
        assert_eq!(cache.load().await.unwrap().synced_at, 3);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(cache.file()).unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn snapshot_drops_in_flight_sends_and_keeps_the_last_hundred() {
        let mut state = AppState::new(HashMap::new());
        let mut rows: Vec<Arc<Message>> = (0..150).map(|n| Arc::new(message("a", &format!("m{n}"), n))).collect();
        rows.push(Arc::new(Message { temp_guid: Some("temp-1".into()), ..message("a", "temp-1", 200) }));
        state.messages.insert("a".into(), rows);
        state.messages.insert("b".into(), vec![Arc::new(Message { temp_guid: Some("temp-2".into()), ..message("b", "temp-2", 1) })]);
        state.messages.insert("never paged".into(), vec![Arc::new(message("never paged", "m", 1))]);
        state.reach = HashMap::from([("a".into(), Reach::From(0)), ("b".into(), Reach::From(0))]);
        let snapshot = snapshot_for_cache(&state, vec![], HashMap::new());
        assert!(!snapshot.messages.contains_key("never paged"));
        assert_eq!(snapshot.messages["a"].len(), 100);
        assert_eq!(snapshot.messages["a"][99].guid, "m149");
        assert!(!snapshot.messages.contains_key("b"));
    }

    /// `cargo test -p messages-core --release -- --ignored --nocapture cache_parse_timing`
    #[test]
    #[ignore]
    fn cache_parse_timing() {
        let chats: Vec<Arc<Chat>> = (0..40)
            .map(|n| Arc::new(Chat { guid: format!("iMessage;-;+1555000{n:04}"), identifier: format!("+1555000{n:04}"), last_activity: n, ..Chat::default() }))
            .collect();
        let mut messages = HashMap::new();
        for chat in &chats {
            let rows = (0..100)
                .map(|n| {
                    let mut row = message(&chat.guid, &format!("{}-{n}", chat.guid), n);
                    row.text = "A reasonably ordinary message, about the length people actually type 👍".into();
                    row.service = Service::IMessage;
                    if n % 10 == 0 {
                        row.attachments.push(Attachment {
                            guid: format!("att-{n}"),
                            name: "IMG_0001.HEIC".into(),
                            mime: "image/jpeg".into(),
                            bytes: 1_000_000,
                            width: Some(1200),
                            height: Some(800),
                            measured: true,
                            is_sticker: false,
                            local_path: Some(PathBuf::from("/home/me/.cache/messages/attachments/0123456789abcdef.jpg")),
                            hidden: false,
                            duration_ms: None,
                        });
                    }
                    Arc::new(row)
                })
                .collect();
            messages.insert(chat.guid.clone(), rows);
        }
        let state = CachedState { version: VERSION, synced_at: 0, cursor: None, selected_chat: None, chats, messages, contacts: Arc::new(vec![]), outbox: vec![], deleting: vec![], read_at: HashMap::new(), account: None, announced: vec![] };
        let bytes = serde_json::to_vec(&state).unwrap();
        let started = std::time::Instant::now();
        let runs = 20;
        for _ in 0..runs {
            let parsed: CachedState = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(parsed.chats.len(), 40);
        }
        println!("state.json {} KiB, parse {:?} per load", bytes.len() / 1024, started.elapsed() / runs);
    }
}
