//! Store events to view notifies (docs/rust-architecture.md, "How a change reaches a view"): a
//! `StoreEvent` broadcast turns into `cx.notify` on only the entities watching the topic it
//! touched. Views register once with `Bridge::watch(cx, topic, &cx.weak_entity())`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::Duration;

use messages_core::config::Config;
use messages_core::conversations::conversation_guid;
use messages_core::store::Incoming;
use messages_core::{MessagesStore, StoreEvent};
use nd::prelude::*;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Topic {
    ChatList,
    Chat(String),
    Thread(String),
    Message(String),
    Typing(String),
    /// The download of the attachment with this guid.
    Download(String),
    Selection,
    Draft(String),
    ComposerMode(String),
    Connection,
    Contacts,
    Scheduled,
    FaceTime,
    Locations,
    Focus,
    Error,
    Exporting,
    GifFavorites,
}

struct Watcher {
    id: EntityId,
    alive: Box<dyn Fn() -> bool>,
}

type OnIncoming = Rc<dyn Fn(&Incoming, &mut App)>;

#[derive(Default)]
struct State {
    watchers: HashMap<Topic, Vec<Watcher>>,
    on_incoming: Option<OnIncoming>,
    /// Bumped by every `drain`, so the pump of a store that was replaced stops.
    epoch: u64,
    selection_revision: u64,
}

/// An app global. nd's `App` hands out globals by shared reference only, so the state sits in
/// a `RefCell`.
#[derive(Default)]
pub struct Bridge(RefCell<State>);

impl Bridge {
    pub fn install(cx: &mut App) {
        cx.set_global(Bridge::default());
        cx.set_global(StoreHandle(None));
        #[cfg(unix)]
        stop_store_at_exit();
    }

    fn get(cx: &mut App) -> std::cell::RefMut<'_, State> {
        if !cx.has_global::<Bridge>() {
            cx.set_global(Bridge::default());
        }
        cx.global::<Bridge>().0.borrow_mut()
    }

    /// Registers `entity`'s interest in `topic`; a second call for the same pair is a no-op.
    pub fn watch<V: 'static>(cx: &mut App, topic: Topic, entity: &WeakEntity<V>) {
        let id = entity.entity_id();
        let weak = entity.clone();
        let mut state = Self::get(cx);
        let watchers = state.watchers.entry(topic).or_default();
        if !watchers.iter().any(|w| w.id == id) {
            watchers.push(Watcher { id, alive: Box::new(move || weak.upgrade().is_some()) });
        }
    }

    /// Drops `entity`'s interest in `topic`, and the topic once nobody watches it.
    pub fn unwatch(cx: &mut App, topic: &Topic, id: EntityId) {
        let mut state = Self::get(cx);
        let watchers = &mut state.watchers;
        let Some(entities) = watchers.get_mut(topic) else { return };
        entities.retain(|w| w.id != id && (w.alive)());
        if entities.is_empty() {
            watchers.remove(topic);
        }
    }

    /// The one handler for `StoreEvent::Incoming` (the desktop notification).
    pub fn on_incoming(cx: &mut App, handler: impl Fn(&Incoming, &mut App) + 'static) {
        Self::get(cx).on_incoming = Some(Rc::new(handler));
    }

    /// Every member chat guid an event names folds to its conversation's primary guid, so a raw
    /// socket event and the merged thread it repaints agree on one topic.
    fn topics_for(cx: &App, event: &StoreEvent) -> Vec<Topic> {
        let fold = |guid: &str| match store(cx) {
            Some(store) => conversation_guid(&store.state().grouping, guid).to_owned(),
            None => guid.to_owned(),
        };
        match event {
            StoreEvent::Connection => vec![Topic::Connection],
            StoreEvent::ChatList => vec![Topic::ChatList],
            StoreEvent::Chat(guid) => vec![Topic::Chat(fold(guid))],
            StoreEvent::Thread(guid) => vec![Topic::Thread(fold(guid))],
            StoreEvent::Message { chat_guid, message_guid } => {
                vec![Topic::Message(message_guid.clone()), Topic::Thread(fold(chat_guid))]
            }
            StoreEvent::Typing(guid) => vec![Topic::Typing(fold(guid))],
            StoreEvent::Download(guid) => vec![Topic::Download(guid.clone())],
            StoreEvent::Selection => vec![Topic::Selection],
            StoreEvent::Draft(guid) => vec![Topic::Draft(fold(guid))],
            StoreEvent::ComposerMode(guid) => vec![Topic::ComposerMode(fold(guid))],
            StoreEvent::Contacts => vec![Topic::Contacts],
            StoreEvent::Scheduled => vec![Topic::Scheduled],
            StoreEvent::FaceTime => vec![Topic::FaceTime],
            StoreEvent::Locations => vec![Topic::Locations],
            StoreEvent::Focus => vec![Topic::Focus],
            StoreEvent::Error => vec![Topic::Error],
            StoreEvent::Exporting => vec![Topic::Exporting],
            StoreEvent::GifFavorites => vec![Topic::GifFavorites],
            StoreEvent::Incoming(_) => vec![],
        }
    }

    pub(crate) fn selection_revision(cx: &App) -> u64 {
        cx.global::<Bridge>().0.borrow().selection_revision
    }

    fn dispatch(cx: &mut App, topic: &Topic) {
        let ids: Vec<EntityId> = {
            let mut state = Self::get(cx);
            if *topic == Topic::Selection {
                state.selection_revision += 1;
            }
            let watchers = &mut state.watchers;
            let Some(entities) = watchers.get_mut(topic) else { return };
            entities.retain(|w| (w.alive)());
            let ids = entities.iter().map(|w| w.id).collect::<Vec<_>>();
            if ids.is_empty() {
                watchers.remove(topic);
            }
            ids
        };
        for id in ids {
            cx.notify(id);
        }
    }

    fn dispatch_all(cx: &mut App) {
        let topics: Vec<Topic> = Self::get(cx).watchers.keys().cloned().collect();
        for topic in topics {
            Self::dispatch(cx, &topic);
        }
    }

    /// Delivers one store event; the pump and tests call it.
    pub fn deliver(cx: &mut App, event: Result<StoreEvent, tokio::sync::broadcast::error::RecvError>) {
        match event {
            Ok(StoreEvent::Incoming(incoming)) => {
                let handler = Self::get(cx).on_incoming.clone();
                if let Some(handler) = handler {
                    handler(&incoming, cx);
                }
            }
            Ok(event) => {
                for topic in Self::topics_for(cx, &event) {
                    Self::dispatch(cx, &topic);
                }
                if matches!(event, StoreEvent::ChatList | StoreEvent::Chat(_)) {
                    crate::notify::sync_tray(cx);
                }
            }
            // A lagged receiver missed events: every registered view repaints once.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                Self::dispatch_all(cx);
                crate::notify::sync_tray(cx);
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {}
        }
    }

    /// Makes `store` current and pumps its broadcast channel into views for as long as it is.
    pub fn drain(cx: &mut App, store: MessagesStore) {
        set_store(cx, store.clone());
        let epoch = {
            let mut state = Self::get(cx);
            state.epoch += 1;
            state.selection_revision += 1;
            state.epoch
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut events = store.events();
        crate::rt::handle().spawn(async move {
            loop {
                let event = events.recv().await;
                let closed = matches!(event, Err(tokio::sync::broadcast::error::RecvError::Closed));
                if tx.send(event).is_err() || closed {
                    break;
                }
            }
        });
        crate::rt::pump(rx, move |event, cx| {
            let current = Self::get(cx).epoch == epoch;
            if current {
                Self::deliver(cx, event);
            }
        });
    }
}

/// The current store, once a connection (or the demo) is configured.
#[derive(Clone, Default)]
pub struct StoreHandle(pub Option<MessagesStore>);

/// The store in use, or the last one that was, for `stop_store`: at exit there is no `App`.
static LAST: Mutex<Option<MessagesStore>> = Mutex::new(None);
/// Longer than `MessagesStore::stop` takes when the store it follows still has to stop too.
const QUIT_GRACE: Duration = Duration::from_secs(20);

pub fn set_store(cx: &mut App, store: MessagesStore) {
    *LAST.lock().unwrap() = Some(store.clone());
    cx.set_global(StoreHandle(Some(store)));
}

/// Waits for the store to stop, and with that for what was just written to be on disk.
pub fn stop_store() {
    let Some(store) = LAST.lock().ok().and_then(|mut last| last.take()) else { return };
    // Not `block_on`: at exit the thread's locals, tokio's among them, are gone.
    let (done, stopped) = std::sync::mpsc::channel();
    crate::rt::detach(async move {
        store.stop().await;
        let _ = done.send(());
    });
    let _ = stopped.recv_timeout(QUIT_GRACE);
}

/// AppKit ends the process inside `Application::run`, for Quit as for a logout.
#[cfg(unix)]
fn stop_store_at_exit() {
    extern "C" fn at_exit() {
        let _ = std::panic::catch_unwind(stop_store);
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: `at_exit` is a plain function that never unwinds.
    ONCE.call_once(|| unsafe {
        libc::atexit(at_exit);
    });
}

pub fn store(cx: &App) -> Option<MessagesStore> {
    cx.try_global::<StoreHandle>().and_then(|handle| handle.0.clone())
}

/// The effective core config: `config.json` with the settings and environment over it.
#[derive(Clone, Default)]
pub struct ConfigHandle(pub Config);

pub fn config(cx: &App) -> Option<&Config> {
    cx.try_global::<ConfigHandle>().map(|handle| &handle.0)
}
