//! The message of New Message between the click on Send and its conversation, on disk beside the
//! state cache. Nothing in here is ever sent by itself: it is what New Message shows again.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::transport::UPLOAD_LIMIT;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Recipient {
    pub address: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMessage {
    pub recipients: Vec<Recipient>,
    pub text: String,
    #[serde(default)]
    pub files: Vec<PathBuf>,
    /// The server was asked to start the conversation and never said what became of that.
    #[serde(default)]
    pub asked: bool,
}

/// The message as it is kept, and why no conversation started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotStarted {
    pub message: NewMessage,
    pub why: String,
}

/// Keeps the one unsent message and the copies of its files in `<cache_dir>/new-message`.
pub(crate) struct Keeper {
    dir: PathBuf,
    /// The last change that was asked for. An older one that is still waiting is left out.
    newest: AtomicU64,
    /// The change whose files the outbox has taken over, 0 for none. The outbox may not be on disk yet.
    handed: AtomicU64,
    held: Arc<tokio::sync::Mutex<Held>>,
}

#[derive(Default)]
struct Held {
    /// The change that is on disk, 0 for none.
    written: u64,
    /// The copies that belong to it.
    files: Vec<PathBuf>,
    closed: bool,
}

impl Keeper {
    pub fn new(cache_dir: &Path) -> Self {
        Self {
            dir: cache_dir.join("new-message"),
            newest: AtomicU64::new(1),
            handed: AtomicU64::new(0),
            held: Arc::default(),
        }
    }

    fn draft(&self) -> PathBuf {
        self.dir.join("draft.json")
    }

    /// Whether `path` is one of the copies.
    pub fn owns(&self, path: &Path) -> bool {
        path.starts_with(&self.dir)
    }

    /// The place of a change among the others, to be taken when it is asked for.
    pub fn turn(&self) -> u64 {
        self.newest.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// The message the run before left.
    pub fn read(&self) -> Option<NewMessage> {
        match read(&self.draft()) {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!("new message: {}", crate::private::scrub(error));
                None
            }
        }
    }

    /// Writes `message` down with a copy of each file that is not one yet, and returns it with
    /// the copies. None when a newer change came before this one's turn.
    pub async fn keep(&self, turn: u64, message: NewMessage) -> std::io::Result<Option<NewMessage>> {
        let mut held = self.held.clone().lock_owned().await;
        if held.closed {
            return Err(std::io::Error::other("Messages is closing"));
        }
        if self.newest.load(Ordering::SeqCst) != turn {
            return Ok(None);
        }
        let (dir, draft) = (self.dir.clone(), self.draft());
        let handed = held.written != 0 && self.handed.load(Ordering::SeqCst) == held.written;
        run(move || {
            let batch = dir.join(format!("{}-{:08x}", crate::store::now_ms(), fastrand::u32(..)));
            let kept = stage(&dir, &batch, message).and_then(|kept| write(&draft, &kept).map(|()| kept));
            if kept.is_err() {
                std::fs::remove_dir_all(&batch).ok();
            }
            let kept = kept?;
            let before = std::mem::replace(&mut held.files, kept.files.clone());
            held.written = turn;
            if !handed {
                before.iter().filter(|file| !kept.files.contains(file)).for_each(|file| remove(file));
            }
            Ok(Some(kept))
        })
        .await
    }

    /// The outbox has the files of the message that `turn` wrote down. Its record goes with
    /// [`Self::release`], once the outbox is on disk.
    pub fn hand_over(&self, turn: u64) {
        self.handed.store(turn, Ordering::SeqCst);
    }

    /// What `release` may let go of after a save that begins now.
    pub fn handed(&self) -> Option<u64> {
        Some(self.handed.load(Ordering::SeqCst)).filter(|turn| *turn != 0)
    }

    pub async fn release(&self, turn: u64) {
        self.drop_draft(Some(turn), false).await;
        self.handed.compare_exchange(turn, 0, Ordering::SeqCst, Ordering::SeqCst).ok();
    }

    /// Removes the message and its copies, unless a newer change was asked for since `turn`.
    pub async fn discard(&self, turn: u64) {
        if self.newest.load(Ordering::SeqCst) == turn {
            self.drop_draft(None, true).await;
        }
    }

    async fn drop_draft(&self, only: Option<u64>, files: bool) {
        let mut held = self.held.clone().lock_owned().await;
        if held.closed || only.is_some_and(|turn| held.written != turn) {
            return;
        }
        let draft = self.draft();
        let dropped = run(move || {
            gone(std::fs::remove_file(draft))?;
            held.written = 0;
            let copies = std::mem::take(&mut held.files);
            if files {
                copies.iter().for_each(|file| remove(file));
            }
            Ok(())
        });
        if let Err(error) = dropped.await {
            tracing::warn!("new message: {}", crate::private::scrub(error));
        }
    }

    /// Takes up what the run before left: `sending` are the copies that are in the outbox or
    /// were sent, `queued` those that still are in it. Copies of nothing are removed.
    pub async fn take_up(&self, sending: HashSet<PathBuf>, queued: HashSet<PathBuf>) {
        let mut held = self.held.clone().lock_owned().await;
        if held.closed || held.written != 0 {
            return;
        }
        let (dir, draft) = (self.dir.clone(), self.draft());
        let taken = run(move || {
            // One that cannot be read says nothing about which copies are still wanted.
            let message = read(&draft)?;
            if let Some(message) = message {
                if message.files.iter().any(|file| sending.contains(file)) {
                    gone(std::fs::remove_file(&draft))?;
                } else {
                    (held.written, held.files) = (1, message.files);
                }
            }
            for batch in list(&dir)?.into_iter().filter(|entry| entry.is_dir()) {
                for file in list(&batch)?.iter().map(|place| list(place)).collect::<std::io::Result<Vec<_>>>()?.concat()
                {
                    if !queued.contains(&file) && !held.files.contains(&file) {
                        remove(&file);
                    }
                }
            }
            Ok(())
        });
        if let Err(error) = taken.await {
            tracing::warn!("new message: {}", crate::private::scrub(error));
        }
    }

    /// Removes the copy of a file that was sent, or that will not be.
    pub async fn let_go(&self, file: PathBuf) {
        let held = self.held.clone().lock_owned().await;
        if held.closed || held.files.contains(&file) {
            return;
        }
        run(move || {
            let _held = held;
            remove(&file);
            Ok(())
        })
        .await
        .ok();
    }

    /// The directory is the next store's from here on.
    pub async fn close(&self) {
        self.held.lock().await.closed = true;
    }
}

async fn run<T: Send + 'static>(act: impl FnOnce() -> std::io::Result<T> + Send + 'static) -> std::io::Result<T> {
    tokio::task::spawn_blocking(act).await.map_err(std::io::Error::other)?
}

fn gone(removed: std::io::Result<()>) -> std::io::Result<()> {
    removed.or_else(|error| if error.kind() == std::io::ErrorKind::NotFound { Ok(()) } else { Err(error) })
}

fn list(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| entry.map(|entry| entry.path())).collect(),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}

fn read(draft: &Path) -> std::io::Result<Option<NewMessage>> {
    match std::fs::read(draft) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Removes a copy and the directories that held nothing else.
fn remove(file: &Path) {
    if let Err(error) = gone(std::fs::remove_file(file)) {
        tracing::warn!("new message: {}", crate::private::scrub(error));
    }
    for dir in file.ancestors().skip(1).take(2) {
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
    }
}

/// `message` with a copy in `batch` in the place of each file that is not a copy yet.
fn stage(dir: &Path, batch: &Path, mut message: NewMessage) -> std::io::Result<NewMessage> {
    private_dir(dir)?;
    for (index, file) in message.files.iter_mut().enumerate() {
        let name = file.file_name().unwrap_or_default();
        // It has to be written down as text, whatever bytes the disk has for it.
        let name = match name.to_str() {
            Some(name) => name.to_owned(),
            None => name.to_string_lossy().replace(char::REPLACEMENT_CHARACTER, "_"),
        };
        let place = batch.join(index.to_string());
        let staged = if file.starts_with(dir) {
            std::fs::metadata(&*file).map(|_| file.clone())
        } else {
            private_dir(&place).and_then(|()| copy(file, place.join(&name)))
        };
        *file = staged.map_err(|error| std::io::Error::other(format!("\"{name}\" could not be read ({error})")))?;
    }
    Ok(message)
}

/// `fs::copy` shares the blocks where the disk can. A hard link would follow a program that
/// writes to the file in place.
fn copy(from: &Path, to: PathBuf) -> std::io::Result<PathBuf> {
    let about = std::fs::metadata(from)?;
    if !about.is_file() {
        return Err(std::io::Error::other("not a file"));
    }
    if about.len() > UPLOAD_LIMIT {
        return Err(std::io::Error::other(format!("larger than {} MB", UPLOAD_LIMIT / 1_000_000)));
    }
    std::fs::copy(from, &to)?;
    // The copy took the permissions over, and with them possibly that nobody writes or removes it.
    #[cfg(unix)]
    std::fs::set_permissions(&to, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    #[cfg(windows)]
    {
        let mut permissions = about.permissions();
        permissions.set_readonly(false);
        std::fs::set_permissions(&to, permissions)?;
    }
    // Windows flushes only a file that is open for writing.
    std::fs::OpenOptions::new().read(true).write(true).open(&to)?.sync_all()?;
    Ok(to)
}

fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn write(draft: &Path, message: &NewMessage) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(message).map_err(std::io::Error::other)?;
    let temp = draft.with_extension("json.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut out = options.open(&temp)?;
    out.write_all(&bytes)?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&temp, draft)?;
    #[cfg(unix)]
    if let Some(dir) = draft.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}
