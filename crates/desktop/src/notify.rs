//! Desktop notifications, the tray item and what the OS tells the app, all through
//! `nd::system`: a message that arrives while Messages is in the background posts a
//! notification, clicking it opens that conversation; the tray shows the unread count.

use std::cell::RefCell;

use messages_core::chat_title;
use messages_core::conversations::{conversation_chats, conversation_unread};
use messages_core::notify::notification_body;
use messages_core::store::{AppState, Incoming};
use nd::prelude::*;
use nd::system::{Notification, SystemEvent, Tray, TrayIcon, TrayMenuItem};

use crate::bridge::{self, Bridge};

const TRAY: &str = "messages";

/// Guid and title of each unread conversation, None without a tray.
type Unread = Option<Vec<(String, String)>>;

/// What the tray lists, so it is only rebuilt when that changes.
struct TrayState {
    shown: RefCell<Unread>,
    draw: fn(Unread),
}

pub fn install(cx: &mut App) {
    cx.set_global(TrayState { shown: RefCell::default(), draw: draw_tray });
    Bridge::on_incoming(cx, post);
    nd::system::on_event(&nd::system::system(), event);
}

/// The open conversation is being used: the store reads it.
pub fn engage(cx: &App) {
    if let Some(store) = bridge::store(cx) {
        let selected = store.state().selected_chat.clone();
        if let Some(guid) = selected {
            store.engage(&guid);
        }
    }
}

pub fn event(event: &SystemEvent, cx: &mut App) {
    match event {
        SystemEvent::NotificationClicked { data, .. } => {
            let chat = data.as_ref().and_then(|d| d.get("chat")).and_then(|c| c.as_str()).map(str::to_owned);
            raise(cx);
            if let (Some(chat), Some(store)) = (chat, bridge::store(cx)) {
                crate::rt::detach(async move { store.open_chat(&chat).await });
            }
        }
        SystemEvent::Tray { item, .. } => match item.as_deref() {
            None | Some("open") => raise(cx),
            Some("new") => {
                raise(cx);
                crate::root::with_root(cx, |root, cx| root.start_new_chat(cx));
            }
            Some("quit") => cx.quit(),
            Some(other) => {
                if let (Some(chat), Some(store)) = (other.strip_prefix("chat:").map(str::to_owned), bridge::store(cx)) {
                    raise(cx);
                    crate::rt::detach(async move { store.open_chat(&chat).await });
                }
            }
        },
        // Coming back to the window with a conversation open reads it, as a click in it would.
        SystemEvent::Activated => {
            engage(cx);
        }
        SystemEvent::Deactivated => {
            if let Some(store) = bridge::store(cx) {
                store.disengage();
            }
        }
        SystemEvent::FileDrop { paths, .. } | SystemEvent::OpenFiles(paths) => {
            let paths = paths.clone();
            crate::root::with_root(cx, |root, cx| root.attach_files(paths, cx));
        }
        _ => {}
    }
}

fn raise(cx: &mut App) {
    let window = cx.window_ids().next();
    if let Some(window) = window {
        cx.activate_window(window);
    }
}

/// A notification for `incoming` while the app is in the background and notifications are on.
fn post(incoming: &Incoming, cx: &mut App) {
    if !crate::settings::get(cx).notifications || nd::system::system().is_active() {
        return;
    }
    let Some(body) = notification_body(&incoming.chat, &incoming.message, incoming.target.as_deref()) else { return };
    let title = chat_title(&incoming.chat);
    let notification = Notification::new(title)
        .body(body)
        .data(serde_json::json!({ "chat": incoming.chat.guid }))
        .action("open", "Open");
    nd::system::spawn(nd::system::system().notifications().show(notification), |shown, _| {
        if let Err(error) = shown {
            tracing::warn!("notification: {}", messages_core::private::scrub(error));
        }
    });
}

fn unread_conversations(state: &AppState) -> Vec<(String, String)> {
    conversation_chats(state)
        .iter()
        .filter(|c| conversation_unread(state, &c.guid))
        .map(|c| (c.guid.clone(), chat_title(c)))
        .collect()
}

/// Keeps the tray item in step with the unread conversations; called whenever a chat or the list changes.
pub fn sync_tray(cx: &mut App) {
    let enabled = crate::settings::get(cx).tray;
    let unread: Unread = bridge::store(cx).filter(|_| enabled).map(|store| unread_conversations(&store.state()));
    let Some(state) = cx.try_global::<TrayState>() else { return };
    if *state.shown.borrow() == unread {
        return;
    }
    state.shown.replace(unread.clone());
    (state.draw)(unread);
}

fn draw_tray(unread: Unread) {
    let count = unread.as_ref().map(Vec::len);
    let system = nd::system::system();
    let Some(unread) = unread else {
        nd::system::spawn(system.tray().remove(nd::system::TrayId(TRAY.into())), |_, _| {});
        return;
    };
    let mut tray = Tray::new(TRAY)
        .icon(TrayIcon::Named(if unread.is_empty() { "message".into() } else { "message.badge".into() }))
        .tooltip(match unread.len() {
            0 => "Messages".to_owned(),
            1 => "Messages: 1 unread conversation".to_owned(),
            n => format!("Messages: {n} unread conversations"),
        })
        .item(TrayMenuItem::item("open", "Open Messages"))
        .item(TrayMenuItem::item("new", "New Message"));
    if !unread.is_empty() {
        tray = tray.item(TrayMenuItem::Separator);
        for (guid, title) in unread.into_iter().take(8) {
            tray = tray.item(TrayMenuItem::item(format!("chat:{guid}"), title));
        }
    }
    tray = tray.item(TrayMenuItem::Separator).item(TrayMenuItem::item("quit", "Quit Messages"));
    if !unread_count_label(count).is_empty() {
        tray = tray.title(unread_count_label(count));
    }
    nd::system::spawn(system.tray().set(tray), |set, _| {
        if let Err(error) = set {
            tracing::warn!("tray: {}", messages_core::private::scrub(error));
        }
    });
}

fn unread_count_label(count: Option<usize>) -> String {
    match count {
        Some(n) if n > 0 => n.to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use messages_core::demo::DemoTransport;
    use messages_core::store::{StoreEvent, StoreOptions};
    use messages_core::{Chat, MessagesStore};
    use nd::backend::{Backend, Constraint, NodeKind, Props, PropsPatch, SurfaceOp};
    use nd::events::EventQueue;
    use nd::test::TestApp;
    use nd_ui::{NodeId, Rect, WindowId};

    #[test]
    fn a_conversation_is_unread_when_any_of_its_chats_is() {
        let chat = |guid: &str, unread| Arc::new(Chat { guid: guid.into(), unread, ..Chat::default() });
        let mut state = AppState::new(Default::default());
        state.chats = vec![chat("phone", false), chat("mail", true), chat("other", false)];
        state.grouping.merged.insert("phone".into(), vec!["phone".into(), "mail".into()]);
        state.grouping.primary_of = [("phone".into(), "phone".into()), ("mail".into(), "phone".into())].into();
        let guids: Vec<String> = unread_conversations(&state).into_iter().map(|(guid, _)| guid).collect();
        assert_eq!(guids, ["phone"]);
    }

    /// Ends the process on the spot, as AppKit does. `TestBackend` lets a quit pass.
    struct QuittingHost;

    impl Backend for QuittingHost {
        fn quit(&mut self) {
            std::process::exit(0);
        }

        fn set_event_queue(&mut self, _events: EventQueue) {}
        fn begin(&mut self, _window: WindowId) {}
        fn create(&mut self, _node: NodeId, _kind: NodeKind, _props: &Props) {}
        fn insert(&mut self, _parent: NodeId, _node: NodeId, _before: Option<NodeId>) {}
        fn move_node(&mut self, _node: NodeId, _parent: NodeId, _before: Option<NodeId>) {}
        fn remove(&mut self, _node: NodeId) {}
        fn update(&mut self, _node: NodeId, _patch: &PropsPatch) {}
        fn set_frame(&mut self, _node: NodeId, _frame: Rect) {}
        fn shows(&mut self, _node: NodeId, _shows: nd_ui::semantics::Shows) {}
        fn surface(&mut self, _node: NodeId, _op: &SurfaceOp) {}
        fn focus(&mut self, _node: Option<NodeId>) {}
        fn release(&mut self, _node: NodeId) {}
        fn commit(&mut self, _window: WindowId) {}
        fn measure(&mut self, _node: NodeId, _constraint: Constraint) -> nd_ui::Size {
            nd_ui::Size::default()
        }
        fn boundary_size(&self, _node: NodeId) -> Option<nd_ui::Size> {
            None
        }
        fn retains_frames(&self) -> bool {
            true
        }
    }

    /// Runs itself again as the app that quits, with a store that writes nothing before it stops.
    #[test]
    fn quitting_from_the_tray_keeps_what_was_just_written() {
        const DIR: &str = "MESSAGES_TEST_QUIT_DIR";
        if let Some(dir) = std::env::var_os(DIR).map(std::path::PathBuf::from) {
            let cache = Some(Arc::new(messages_core::cache::StateCache::new(&dir)));
            let options = StoreOptions { cache, ..StoreOptions::default() };
            let store = MessagesStore::new(Arc::new(DemoTransport::new()), options, crate::rt::handle());
            let mut cx = App::with_backend(Box::new(QuittingHost));
            Bridge::install(&mut cx);
            bridge::set_store(&mut cx, store.clone());
            store.send("chat", "one more thing", None);
            event(&SystemEvent::Tray { tray: nd::system::TrayId(String::new()), item: Some("quit".into()) }, &mut cx);
            panic!("the app is still there after Quit");
        }
        let dir = std::env::temp_dir().join(format!("messages-quit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "notify::tests::quitting_from_the_tray_keeps_what_was_just_written"])
            .env(DIR, &dir)
            .output()
            .unwrap();
        assert!(app.status.success(), "{}", String::from_utf8_lossy(&app.stdout));
        let state: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("state.json")).unwrap()).unwrap();
        assert_eq!(state["outbox"][0]["send"]["text"], "one more thing");
        assert_eq!(state["outbox"].as_array().unwrap().len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_tray_follows_a_change_to_one_chat() {
        let mut cx = TestApp::new();
        let runtime = crate::rt::handle();
        let options = StoreOptions { reconcile_every_ms: Some(0), warm_chats: Some(0), ..StoreOptions::default() };
        let store = MessagesStore::new(Arc::new(DemoTransport::new()), options, runtime.clone());
        runtime.block_on(store.start());
        cx.set_global(TrayState { shown: RefCell::default(), draw: |_| {} });
        cx.set_global(bridge::StoreHandle(Some(store.clone())));
        let shown = |cx: &mut App, guid: &str| {
            Bridge::deliver(cx, Ok(StoreEvent::Chat(guid.to_owned())));
            cx.global::<TrayState>().shown.borrow().as_ref().unwrap().iter().any(|(unread, _)| unread == guid)
        };
        let guid = conversation_chats(&store.state()).iter().find(|chat| !chat.unread).unwrap().guid.clone();
        assert!(!shown(&mut cx, &guid));
        runtime.block_on(store.mark_unread(&guid));
        assert!(shown(&mut cx, &guid));
    }
}
