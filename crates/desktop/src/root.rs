//! The window: conversation list in the sidebar, the open conversation (header, thread,
//! composer) as content, details in the inspector, the switcher and toasts over it all. It owns
//! the store's lifetime and every command the menus and key bindings send.

use std::time::Duration;

use messages_core::config::Config;
use messages_core::conversations::{conversation_chats, conversation_guid, conversation_key, conversation_messages};
use messages_core::model::takes_reaction;
use messages_core::petrel;
use messages_core::private::{link, scrub};
use messages_core::store::Session;
use messages_core::transport::{ConnectionStatus, ReactOptions, TransportKind};
use messages_core::{Capabilities, Message, MessagesStore, StoreOptions, can_answer, chat_title, reaction_part};
use nd::prelude::*;

use crate::actions::*;
use crate::bridge::{Bridge, ConfigHandle, StoreHandle, Topic};
use crate::composer::Carried;
use crate::reactions;
use crate::rows::can_edit;
use crate::ui::Look;
use crate::{composer, connect, details, header, message, new_chat, sidebar, switcher, thread};

const NO_CONVERSATION: &str = "Open a conversation first, then attach files";

/// How long an error toast stays up.
const TOAST_FOR: Duration = Duration::from_secs(6);
/// Sidebar width at and above 900 pt of window; narrower windows get the compact one.
const SIDEBAR_WIDTH: f32 = 320.;
const SIDEBAR_WIDTH_COMPACT: f32 = 248.;
pub const INFO_WIDTH: f32 = 280.;
/// Narrower than this the list and the open conversation take turns on Windows and Linux:
/// libadwaita's split view collapses at 400 sp, and two panes need about 600.
const COMPACT_WIDTH: f32 = 600.;
/// WinUI's title bar search box at its narrowest; the title bar stretches it.
const FLUENT_SEARCH: f32 = 320.;
/// The narrowest the transcript gets beside the open details before the sidebar steps aside.
const TRANSCRIPT_MIN_WIDTH: f32 = 420.;
pub(crate) const INSPECTOR_MIN_WIDTH: f32 = INFO_WIDTH + TRANSCRIPT_MIN_WIDTH;

enum StoreStatus {
    Loading,
    /// No server configured and not the demo: the connect screen is all there is.
    Unconfigured,
    Ready {
        store: MessagesStore,
        key: String,
    },
}

/// A new connection key means a new store; any other change edits the live one. The Mac
/// agent is no part of it: `MessagesStore::set_agent` changes that under a running store.
fn connection_key(config: &Config) -> Option<String> {
    if config.demo {
        return Some("demo".to_owned());
    }
    let server = config.server.as_ref().filter(|s| !s.url.is_empty())?;
    Some([server.url.as_str(), &server.password].join("\u{0}"))
}

/// One plain sentence for a transport error. The raw text goes to the log.
pub fn toast_text(raw: &str) -> SharedString {
    let text = raw.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if has(&[
        "timed out",
        "timeout",
        "connection refused",
        "error sending request",
        "dns error",
        "connection reset",
        "network unreachable",
        "no route to host",
        "connection closed",
    ]) {
        "Could not reach the Mac.".into()
    } else if has(&["status 401", "status 403", "password", "unauthori", "forbidden"]) {
        "The server password was rejected.".into()
    } else if has(&["status 404", "chat does not exist", "not found"]) {
        "The Mac could not find that chat.".into()
    } else {
        raw.to_owned().into()
    }
}

pub struct RootHandle(pub WeakEntity<Root>);

/// Runs `f` on the window's root view, when the window is open.
pub fn with_root(cx: &mut App, f: impl FnOnce(&mut Root, &mut Context<Root>)) {
    let Some(root) = cx.try_global::<RootHandle>().and_then(|h| h.0.upgrade()) else { return };
    root.update(cx, f);
}

/// The settings files changed: the store may need a new connection.
pub fn settings_changed(cx: &mut App) {
    let Some(root) = cx.try_global::<RootHandle>().and_then(|h| h.0.upgrade()) else { return };
    root.update(cx, |root, cx| root.reload_config(cx));
    crate::notify::sync_tray(cx);
}

pub struct Root {
    store: StoreStatus,
    /// The store a connection change ended, for the next one to wait for.
    stopping: Option<MessagesStore>,
    config: Config,
    info_open: bool,
    focus_search: bool,
    pub(crate) new_chat: Option<Entity<new_chat::NewChat>>,
    /// The new message that was sent and did not start a conversation yet, or has files left, on
    /// screen or not. It is what New Message shows until that is over, or it is cancelled.
    pub(crate) unstarted: Option<Entity<new_chat::NewChat>>,
    /// New messages that are not on screen while there is another, the oldest first.
    pub(crate) waiting: Vec<Entity<new_chat::NewChat>>,
    switcher: switcher::Switcher,
    toast: Option<(String, SharedString)>,
    toast_epoch: u64,
    sidebar: Entity<sidebar::Sidebar>,
    header: Entity<header::Header>,
    thread: Entity<thread::Thread>,
    pub(crate) composer: Entity<composer::Composer>,
    details: Entity<details::Details>,
    connect: Entity<connect::Connect>,
    /// The conversation that shows, and whether the new message screen covers it.
    on_screen: (Option<String>, bool),
    /// F12's frame overlay.
    hud: Entity<nd::hud::FrameHud>,
}

impl Root {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::with_config(None, window, cx)
    }

    /// `config: None` reads `config.json` and the settings; tests hand one in.
    pub fn with_config(config: Option<Config>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        cx.set_global(RootHandle(weak.clone()));
        for topic in [Topic::Error, Topic::Selection, Topic::Connection, Topic::ChatList] {
            Bridge::watch(cx, topic, &weak);
        }
        let sidebar = cx.new(|cx| sidebar::Sidebar::new(window, cx));
        let header = cx.new(header::Header::new);
        let thread = cx.new(thread::Thread::new);
        let composer = cx.new(composer::Composer::new);
        let details = cx.new(details::Details::new);
        let connect = cx.new(connect::Connect::new);
        let mut this = Self {
            store: StoreStatus::Loading,
            stopping: None,
            config: Config::default(),
            info_open: false,
            focus_search: false,
            new_chat: None,
            waiting: Vec::new(),
            unstarted: None,
            switcher: switcher::Switcher::default(),
            toast: None,
            toast_epoch: 0,
            sidebar,
            header,
            thread,
            composer,
            details,
            connect,
            on_screen: (None, false),
            hud: cx.new(nd::hud::FrameHud::new),
        };
        match config {
            Some(config) => this.apply_config(config, cx),
            None => this.reload_config(cx),
        }
        this
    }

    /// A root on a store that already runs (the demo for the audit).
    pub fn with_store(config: Config, store: MessagesStore, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self::with_config(Some(Config { demo: false, server: None, ..config.clone() }), window, cx);
        cx.set_global(ConfigHandle(config));
        Bridge::drain(cx, store.clone());
        this.store = StoreStatus::Ready { store, key: "demo".into() };
        this
    }

    /// `config.json` with the environment, then the settings over it.
    pub fn reload_config(&mut self, cx: &mut Context<Self>) {
        let settings = crate::settings::get(cx);
        if let Some(server) = petrel::split_link(&settings.server_url) {
            connect::keep_link(server, cx);
        }
        crate::rt::spawn_for(cx.weak_entity(), messages_core::config::load_config(), move |this, config, cx| {
            let (config, problem) = settings.apply_to(config);
            if crate::settings::agent_problem(cx) != problem {
                cx.set_global(crate::settings::AgentProblem(problem));
                cx.refresh_windows();
            }
            this.apply_config(config, cx);
        });
    }

    /// A new connection key builds a new store (and stops the old one); the same key only
    /// updates what views read from the config.
    pub fn apply_config(&mut self, config: Config, cx: &mut Context<Self>) {
        cx.set_global(ConfigHandle(config.clone()));
        // `MESSAGES_FONT` (or `font` in config.json) sets the text family; unset keeps the
        // platform's. Only a change touches the theme, which re-renders every view.
        if config.font != self.config.font {
            let font = config.font.clone().unwrap_or_default();
            nd::theme::set_app_theme(cx, nd::theme::ThemeRefinement::new().font(font));
        }
        let key = connection_key(&config);
        self.config = config;
        let current = match &self.store {
            StoreStatus::Ready { key, .. } => Some(key.clone()),
            _ => None,
        };
        if key != current || matches!(self.store, StoreStatus::Loading) {
            self.connect_store(key, cx);
        } else if let StoreStatus::Ready { store, .. } = &self.store {
            store.set_agent(self.config.agent.clone());
        }
        for id in [self.header.entity_id(), self.composer.entity_id(), self.thread.entity_id()] {
            App::notify(cx, id);
        }
        cx.notify();
    }

    fn connect_store(&mut self, key: Option<String>, cx: &mut Context<Self>) {
        if let StoreStatus::Ready { store, .. } = &self.store {
            let old = store.clone();
            self.stopping = Some(old.clone());
            crate::rt::detach(async move { old.stop().await });
        }
        let Some(key) = key else {
            self.store = StoreStatus::Unconfigured;
            cx.set_global(StoreHandle(None));
            return;
        };
        let store = {
            let runtime = crate::rt::handle();
            let _guard = runtime.enter();
            build_store(&self.config, runtime.clone(), self.stopping.take())
        };
        let store = match store {
            Ok(store) => store,
            Err(error) => {
                self.store = StoreStatus::Unconfigured;
                cx.set_global(StoreHandle(None));
                return self.report(format!("Not connected: {error}"), cx);
            }
        };
        Bridge::drain(cx, store.clone());
        let starting = store.clone();
        store.spawn(async move { starting.start().await });
        self.store = StoreStatus::Ready { store, key };
        for id in [
            self.sidebar.entity_id(),
            self.header.entity_id(),
            self.thread.entity_id(),
            self.composer.entity_id(),
            self.details.entity_id(),
        ] {
            App::notify(cx, id);
        }
    }

    pub fn store(&self) -> Option<&MessagesStore> {
        match &self.store {
            StoreStatus::Ready { store, .. } => Some(store),
            _ => None,
        }
    }

    fn selected(&self) -> Option<String> {
        let store = self.store()?;
        let state = store.state();
        state.selected_chat.clone().filter(|guid| state.chat(guid).is_some())
    }

    fn selected_chat(&self) -> Option<messages_core::Chat> {
        let store = self.store()?;
        let state = store.state();
        state.selected_chat.as_deref().and_then(|guid| state.chat(guid)).map(|chat| (**chat).clone())
    }

    pub fn start_new_chat(&mut self, cx: &mut Context<Self>) {
        if crate::ui::look(cx) == Look::Adwaita && (self.new_chat.is_some() || self.store().is_none()) {
            return;
        }
        let refused = self.store().and_then(|store| {
            let state = store.state();
            (!state.capabilities.new_chat).then(|| state.off_message("New conversations"))
        });
        if let Some(why) = refused {
            return self.report(why, cx);
        }
        self.set_info(false, cx);
        if self.unstarted.is_none() && !self.waiting.is_empty() {
            self.unstarted = Some(self.waiting.remove(0));
        }
        let root = cx.weak_entity();
        self.new_chat = self.unstarted.clone().or_else(|| Some(cx.new(|cx| new_chat::NewChat::new(root, cx))));
        cx.notify();
    }

    /// Throws the new message away, unless it is on its way.
    pub fn cancel_new_chat(&mut self, cx: &mut Context<Self>) {
        let written = self.unstarted.as_ref().or(self.new_chat.as_ref());
        if written.is_some_and(|new_chat| new_chat.read(cx).busy) {
            return;
        }
        self.unstarted = None;
        self.close_new_chat(cx);
    }

    /// Puts `files` in the conversation `chat`, and gives back those it does not take.
    pub fn hand_over(
        &mut self,
        chat: &str,
        to: Vec<new_chat::Recipient>,
        session: Session,
        files: Vec<Carried>,
        cx: &mut Context<Self>,
    ) -> Vec<Carried> {
        self.composer.update(cx, |composer, cx| composer.take_over(chat, to, session, files, cx))
    }

    /// Files that waited in a conversation of another account or server are a new message of their
    /// own again: what is being written is for others.
    fn take_back(&mut self, cx: &mut Context<Self>) {
        let stranded = self.composer.update(cx, |composer, cx| composer.stranded(cx));
        if stranded.is_empty() {
            return;
        }
        let root = cx.weak_entity();
        for (to, files) in stranded {
            self.waiting.push(cx.new(|cx| new_chat::NewChat::recovered(root.clone(), to, files, cx)));
        }
        self.report(format!("{} The files have not been sent. They are in New Message.", new_chat::moved(cx)), cx);
    }

    /// Shows the new message that has waited longest. The one on screen waits in its place.
    pub fn show_waiting(&mut self, cx: &mut Context<Self>) {
        let shown = self.unstarted.as_ref().or(self.new_chat.as_ref());
        if self.waiting.is_empty() || shown.is_some_and(|shown| shown.read(cx).busy) {
            return;
        }
        let next = self.waiting.remove(0);
        let shown = shown.filter(|shown| !shown.read(cx).is_empty(cx)).cloned();
        self.waiting.extend(shown);
        self.unstarted = Some(next.clone());
        self.new_chat = Some(next);
        cx.notify();
    }

    /// `started` has its conversation. A message that was begun since stays.
    pub fn finish_new_chat(&mut self, started: &Entity<new_chat::NewChat>, cx: &mut Context<Self>) {
        self.unstarted.take_if(|unstarted| unstarted == started);
        self.waiting.retain(|waiting| waiting != started);
        self.new_chat.take_if(|shown| shown == started);
        cx.notify();
    }

    pub fn close_new_chat(&mut self, cx: &mut Context<Self>) {
        self.new_chat = None;
        cx.notify();
    }

    /// Back from the conversation (or the new message) to the list, in a window too narrow for
    /// both.
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        if self.info_open && crate::ui::look(cx) == Look::Adwaita {
            self.set_info(false, cx);
        } else if self.new_chat.is_some() {
            self.close_new_chat(cx);
        } else if let Some(store) = self.store().cloned() {
            crate::rt::detach(async move { store.select_chat(None).await });
        }
    }

    pub fn set_info(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.info_open != open {
            self.info_open = open;
            self.details.update(cx, |details, cx| details.set_open(open, cx));
            let header = self.header.entity_id();
            App::notify(cx, header);
            cx.notify();
        }
    }

    pub fn info_open(&self) -> bool {
        self.info_open
    }

    /// Files dropped on the window or picked: staged in the composer of the open chat.
    pub fn attach_files(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if let Some(new_chat) = &self.new_chat {
            new_chat.update(cx, |new_chat, cx| new_chat.attach_files(paths, cx));
            return;
        }
        let Some(chat) = self.selected() else {
            self.report(NO_CONVERSATION.to_owned(), cx);
            return;
        };
        self.composer.update(cx, |composer, cx| composer.stage_files_in(&chat, paths, cx));
    }

    fn open_chat(&mut self, guid: String, cx: &mut Context<Self>) {
        self.new_chat = None;
        cx.notify();
        if let Some(store) = self.store().cloned() {
            crate::rt::detach(async move { store.open_chat(&guid).await });
        }
    }

    /// Cmd/Ctrl+]/[ and Shift+arrows: the next or previous conversation, wrapping.
    fn step_conversation(&mut self, delta: i32, cx: &mut Context<Self>) {
        let Some(store) = self.store() else { return };
        let guid = {
            let state = store.state();
            let chats = conversation_chats(&state);
            if chats.is_empty() {
                return;
            }
            let n = chats.len() as i32;
            let index = state.selected_chat.as_deref().and_then(|guid| chats.iter().position(|c| c.guid == guid));
            let next = match index {
                Some(index) => (index as i32 + delta).rem_euclid(n),
                None => (delta.rem_euclid(n) + n - 1) % n,
            };
            chats[next as usize].guid.clone()
        };
        self.open_chat(guid, cx);
    }

    /// Cmd/Ctrl+1..6: the n-th tapback on the newest incoming message that can take one.
    fn quick_tapback(&mut self, n: usize) {
        let Some(store) = self.store().cloned() else { return };
        let Some(kind) = messages_core::TapbackKind::NAMED.get(n.saturating_sub(1)).copied() else { return };
        let target = {
            let state = store.state();
            if !state.capabilities.reactions {
                return;
            }
            let Some(chat) = state.selected_chat.clone() else { return };
            conversation_messages(&state, &chat)
                .into_iter()
                .rev()
                .find(|m| !m.from_me && m.group_event.is_none() && can_answer(m))
                .map(|m| {
                    let part = reaction_part(&m, None);
                    let remove = m.tapbacks.iter().any(|t| t.from_me && t.part == part && t.kind == kind);
                    let options = ReactOptions { emoji: None, remove, part_index: (part > 0).then_some(part) };
                    (m.chat_guid.clone(), m.guid.clone(), options)
                })
        };
        if let Some((chat, message, options)) = target {
            crate::rt::detach(async move { store.react(&chat, &message, kind, options).await });
        }
    }

    /// The store's error, as a toast for six seconds, then cleared.
    fn sync_toast(&mut self, cx: &mut Context<Self>) {
        let error = self.store().and_then(|store| store.state().error.clone());
        let Some(raw) = error else {
            // What is shown without a store is no store's error, and goes by itself.
            if self.store().is_some() {
                self.toast = None;
            }
            return;
        };
        if self.toast.as_ref().is_some_and(|(shown, _)| *shown == raw) {
            return;
        }
        tracing::warn!("transport: {}", scrub(&raw));
        self.show_toast(raw, cx);
    }

    /// Shows `raw` as the store's error, or without a store on its own.
    pub fn report(&mut self, raw: String, cx: &mut Context<Self>) {
        match self.store() {
            Some(store) => store.report(raw),
            None => self.show_toast(raw, cx),
        }
        cx.notify();
    }

    fn show_toast(&mut self, raw: String, cx: &mut Context<Self>) {
        self.toast = Some((raw.clone(), toast_text(&raw)));
        self.toast_epoch += 1;
        let epoch = self.toast_epoch;
        let weak = cx.weak_entity();
        crate::rt::after(TOAST_FOR, move |cx| {
            weak.update(cx, |this, cx| {
                if this.toast_epoch == epoch {
                    this.clear_toast(cx);
                }
            });
        });
    }

    pub(crate) fn clear_toast(&mut self, cx: &mut Context<Self>) {
        if let Some(store) = self.store() {
            store.clear_error();
        }
        self.toast = None;
        cx.notify();
    }

    fn handle_chat_action(&mut self, guid: &str, f: impl FnOnce(MessagesStore, String) + 'static) {
        if let Some(store) = self.store().cloned() {
            f(store, guid.to_owned());
        }
    }

    fn delete_chat(&mut self, guid: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(store) = self.store().cloned() else { return };
        let title = store.state().chat(&guid).map(|chat| chat_title(chat)).unwrap_or_default();
        window.confirm(
            cx,
            format!("Delete \u{201c}{title}\u{201d}?"),
            Some("The conversation is removed on your Mac and on every device that syncs with it.".into()),
            "Delete",
            move |confirmed, _| {
                if confirmed {
                    crate::rt::detach(async move { store.delete_chat(&guid).await });
                }
            },
        );
    }

    pub fn switcher_mut(&mut self) -> &mut switcher::Switcher {
        &mut self.switcher
    }

    /// Message and attachment commands: menus and taps dispatch them from wherever focus is
    /// (often the composer), so they land here and go to the thread.
    fn message_actions<E: InteractiveElement>(&self, root: E, cx: &mut Context<Self>) -> E {
        root.on_action(cx.listener(|this, Reply(at): &Reply, _, _| {
            if let Some((store, chat)) = this.target(at, message::can_reply) {
                store.set_replying_to(&chat, Some(&at.message));
            }
        }))
        .on_action(cx.listener(|this, CopyText(at): &CopyText, _, _| {
            let Some((store, _)) = this.target(at, |m, _| m.date_retracted.is_none()) else { return };
            let text = store.state().find_message(&at.chat, &at.message).map(|m| m.text.clone());
            if let Some(text) = text {
                nd::system::spawn(nd::system::system().clipboard().write_text(text), |_, _| {});
            }
        }))
        .on_action(cx.listener(|this, Translate(at): &Translate, _, cx| {
            if this.target(at, |m, _| m.date_retracted.is_none()).is_some() {
                this.thread.update(cx, |thread, cx| thread.toggle_translation(&at.message, cx));
            }
        }))
        .on_action(cx.listener(|this, Edit(at): &Edit, _, _| {
            if let Some((store, chat)) = this.target(at, |m, can| can.edit && can_edit(m, crate::ui::now_ms())) {
                store.set_editing(&chat, Some(&at.message));
            }
        }))
        .on_action(cx.listener(|this, Unsend(at): &Unsend, _, _| {
            let can = |m: &Message, can: &Capabilities| can.unsend && message::can_unsend(m, crate::ui::now_ms());
            if let Some((store, chat)) = this.target(at, can) {
                let message = at.message.clone();
                crate::rt::detach(async move { store.unsend(&chat, &message).await });
            }
        }))
        .on_action(cx.listener(|this, Retry(at): &Retry, _, _| {
            if let Some((store, chat)) = this.target(at, |m, _| message::failed(m)) {
                store.retry(&chat, &at.message);
            }
        }))
        .on_action(cx.listener(|this, Discard(at): &Discard, _, _| {
            if let Some((store, chat)) = this.target(at, |m, _| message::failed(m)) {
                store.discard(&chat, &at.message);
            }
        }))
        .on_action(cx.listener(|this, NotifyAnyway(at): &NotifyAnyway, _, _| {
            if let Some((store, chat)) = this.target(at, |m, can| can.notify_anyway && m.date_retracted.is_none()) {
                let message = at.message.clone();
                crate::rt::detach(async move { store.notify_silenced(&chat, &message).await });
            }
        }))
        .on_action(cx.listener(|this, OpenThread(at): &OpenThread, _, cx| {
            if this.is_open(&at.chat) {
                this.thread.update(cx, |thread, cx| thread.open_reply_thread(&at.message, cx));
            }
        }))
        .on_action(cx.listener(|this, OpenEmoji { at, part }: &OpenEmoji, window, cx| {
            let takes = |m: &Message, can: &Capabilities| can.emoji_reactions && message::can_react(m, can);
            let Some((store, _)) = this.target(at, takes) else { return };
            let state = store.state();
            let Some(message) = state.find_message(&at.chat, &at.message).cloned() else { return };
            let counts = state.reaction_counts.clone();
            drop(state);
            reactions::open_picker(at, &message, *part, &counts, window, cx);
        }))
        .on_action(cx.listener(|this, JumpTo(at): &JumpTo, _, cx| {
            if this.is_open(&at.chat) {
                this.thread.update(cx, |thread, cx| thread.jump_to(&at.message, cx));
            }
        }))
        .on_action(cx.listener(|this, action: &React, _, _| {
            if let Some((store, _)) = this.target(&action.at, |m, can| takes_reaction(m, action.kind, can)) {
                let React { at, kind, emoji, part, remove } = action.clone();
                let options = ReactOptions { emoji, remove, part_index: (part > 0).then_some(part) };
                crate::rt::detach(async move { store.react(&at.chat, &at.message, kind, options).await });
            }
        }))
        .on_action(cx.listener(|this, OpenAttachment(r): &OpenAttachment, _, cx| {
            if this.has_attachment(r) {
                this.thread.update(cx, |thread, cx| thread.open_attachment(r, cx, |_, _| {}));
            }
        }))
        .on_action(cx.listener(|this, PlayVoiceNote(r): &PlayVoiceNote, _, cx| {
            if this.has_attachment(r) {
                this.thread.update(cx, |thread, cx| thread.toggle_audio(r, cx));
            }
        }))
        .on_action(cx.listener(|this, SaveAttachment(r): &SaveAttachment, window, cx| {
            if this.has_attachment(r) {
                let window = window.id();
                this.thread.update(cx, |thread, cx| thread.save_attachment(r, window, cx, |_, _| {}));
            }
        }))
        .on_action(cx.listener(|this, CopyAttachment(r): &CopyAttachment, _, cx| {
            if this.has_attachment(r) {
                this.thread.update(cx, |thread, cx| thread.copy_attachment(r, cx, |_, _| {}));
            }
        }))
        .on_action(cx.listener(|this, CopyAttachmentName(r): &CopyAttachmentName, _, _| {
            let name = this.store().filter(|_| this.has_attachment(r)).and_then(|s| {
                s.state()
                    .find_message(&r.at.chat, &r.at.message)
                    .and_then(|m| m.attachments.iter().find(|a| a.guid == r.attachment).map(|a| a.name.clone()))
            });
            if let Some(name) = name {
                nd::system::spawn(nd::system::system().clipboard().write_text(name), |_, _| {});
            }
        }))
        .on_action(cx.listener(|this, Download(r): &Download, _, cx| {
            if this.has_attachment(r) {
                this.thread.update(cx, |thread, cx| thread.download(r, cx));
            }
        }))
        .on_action(cx.listener(|this, Transcribe(r): &Transcribe, _, cx| {
            if this.has_attachment(r) {
                this.thread.update(cx, |thread, cx| thread.transcribe(r, cx));
            }
        }))
        .on_action(cx.listener(|this, ShowAttachment(r): &ShowAttachment, window, cx| {
            if this.has_attachment(r) {
                let window = window.id();
                this.thread.update(cx, |thread, cx| thread.show_attachment(r, window, cx));
            }
        }))
    }

    /// Whether `chat` is of the conversation on screen. A menu outlives a switch to another one.
    fn is_open(&self, chat: &str) -> bool {
        let Some(store) = self.store().filter(|_| self.new_chat.is_none()) else { return false };
        let state = store.state();
        let primary = |guid| conversation_guid(&state.grouping, guid);
        state.selected_chat.as_deref().is_some_and(|open| primary(open) == primary(chat))
    }

    /// The store and the conversation a chosen action goes to, which replies, drafts and edits
    /// key on. `None` once the conversation is no longer open or the message no longer takes it.
    fn target(
        &self,
        at: &MessageRef,
        takes: impl FnOnce(&Message, &Capabilities) -> bool,
    ) -> Option<(MessagesStore, String)> {
        let store = self.store().filter(|_| self.is_open(&at.chat))?;
        let state = store.state();
        let message = state.find_message(&at.chat, &at.message)?;
        takes(message, &state.capabilities)
            .then(|| (store.clone(), conversation_guid(&state.grouping, &at.chat).to_owned()))
    }

    fn has_attachment(&self, r: &AttachmentRef) -> bool {
        let there = |m: &Message, _: &Capabilities| {
            m.date_retracted.is_none() && m.attachments.iter().any(|a| a.guid == r.attachment)
        };
        self.target(&r.at, there).is_some()
    }

    fn actions<E: InteractiveElement>(&self, root: E, pairing: bool, cx: &mut Context<Self>) -> E {
        let root = self.message_actions(root.key_context(CONTEXT), cx);
        root.on_action(cx.listener(|this, _: &Dismiss, _, cx| {
            if this.switcher.open {
                this.switcher.close();
            } else if this.new_chat.is_some() {
                this.new_chat = None;
            } else if this.info_open {
                this.set_info(false, cx);
            } else {
                cx.propagate();
                return;
            }
            cx.notify();
        }))
        .on_action(cx.listener(|this, _: &NewChat, _, cx| this.start_new_chat(cx)))
        .on_action(cx.listener(|this, _: &OpenSwitcher, _, cx| {
            this.switcher.open();
            cx.notify();
        }))
        .on_action(cx.listener(move |this, _: &FocusSearch, window, cx| {
            if pairing {
                return;
            }
            if crate::ui::look(cx) != Look::Adwaita {
                this.sidebar.update(cx, |sidebar, cx| sidebar.focus_search(window, cx));
                return;
            }
            if window.viewport_size().width < COMPACT_WIDTH {
                if this.new_chat.is_some() {
                    return;
                }
                this.set_info(false, cx);
                if this.selected().is_some() {
                    this.go_back(cx);
                }
            } else if window.viewport_size().width < INSPECTOR_MIN_WIDTH + SIDEBAR_WIDTH_COMPACT {
                this.set_info(false, cx);
            }
            this.focus_search = true;
            cx.notify();
        }))
        .on_action(cx.listener(|this, _: &NavigateBack, window, cx| {
            if this.info_open || this.new_chat.is_some() || window.viewport_size().width < COMPACT_WIDTH {
                this.go_back(cx);
            } else {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|this, _: &OpenMenu, window, _| {
            let id = window.id();
            let chat = this.selected_chat();
            // The window tree is borrowed during action dispatch.
            nd::system::spawn(async {}, move |(), cx| {
                let menu = ContextMenu::default();
                let (node, frame, items) = if let Some((node, frame)) = cx.node_with_id(id, "primary-menu") {
                    (node, frame, primary_items(menu))
                } else if let Some((node, frame)) = cx.node_with_id(id, "conversation-menu")
                    && let Some(chat) = chat
                {
                    (node, frame, header::conversation_items(menu, &chat, cx))
                } else {
                    return;
                };
                let below = frame.map_or(0., |f| f.size.height);
                nd::components::services::show_context_menu(cx, id, node, 0., below, items);
            });
        }))
        .on_action(cx.listener(|this, _: &CatchUp, _, cx| {
            this.header.update(cx, |header, cx| header.catch_me_up(cx));
        }))
        .on_action(cx.listener(|this, _: &ToggleInfo, _, cx| {
            if this.new_chat.is_none() && this.selected().is_some() {
                this.set_info(!this.info_open, cx);
            }
        }))
        .on_action(cx.listener(|_, _: &OpenSettings, _, cx| connect::open_settings_window(cx)))
        .on_action(cx.listener(|this, _: &MarkUnread, _, _| {
            if let (Some(store), Some(guid)) = (this.store().cloned(), this.selected()) {
                crate::rt::detach(async move { store.mark_unread(&guid).await });
            }
        }))
        .on_action(cx.listener(|this, _: &NextConversation, _, cx| this.step_conversation(1, cx)))
        .on_action(cx.listener(|this, _: &PrevConversation, _, cx| this.step_conversation(-1, cx)))
        .on_action(cx.listener(|this, QuickTapback(n): &QuickTapback, _, _| this.quick_tapback(*n)))
        .on_action(cx.listener(|_, _: &ReportIssue, _, _| {
            if let Some(bundle) = nd::report_issue("user report") {
                let _ = nd::system::reveal_path(&bundle);
            }
        }))
        .on_action(cx.listener(|this, OpenChat(guid): &OpenChat, _, cx| this.open_chat(guid.clone(), cx)))
        .on_action(cx.listener(|this, TogglePin(guid): &TogglePin, _, _| {
            this.handle_chat_action(guid, |store, guid| store.toggle_pin(&guid));
        }))
        .on_action(cx.listener(|this, ToggleMute(guid): &ToggleMute, _, _| {
            this.handle_chat_action(guid, |store, guid| store.toggle_mute(&guid));
        }))
        .on_action(cx.listener(|this, ToggleReceipts(guid): &ToggleReceipts, _, _| {
            this.handle_chat_action(guid, |store, guid| store.toggle_read_receipts(&guid));
        }))
        .on_action(cx.listener(|this, MarkChatRead(guid): &MarkChatRead, _, _| {
            this.handle_chat_action(guid, |store, guid| crate::rt::detach(async move { store.mark_read(&guid).await }));
        }))
        .on_action(cx.listener(|this, MarkChatUnread(guid): &MarkChatUnread, _, _| {
            this.handle_chat_action(guid, |store, guid| {
                crate::rt::detach(async move { store.mark_unread(&guid).await })
            });
        }))
        .on_action(cx.listener(|this, ShowDetails(guid): &ShowDetails, _, cx| {
            this.open_chat(guid.clone(), cx);
            this.set_info(true, cx);
        }))
        .on_action(cx.listener(|this, ExportChat(guid): &ExportChat, _, _| {
            this.handle_chat_action(guid, |store, guid| {
                crate::rt::detach(async move { store.export_conversation(&guid).await })
            });
        }))
        .on_action(
            cx.listener(|this, DeleteChat(guid): &DeleteChat, window, cx| this.delete_chat(guid.clone(), window, cx)),
        )
        .on_action(cx.listener(|_, OpenLink(url): &OpenLink, _, _| {
            if let Err(error) = nd::system::open_url(url) {
                tracing::warn!("open {}: {}", link(url), scrub(error));
            }
        }))
        .on_action(cx.listener(|_, CopyAddress(address): &CopyAddress, _, _| {
            nd::system::spawn(nd::system::system().clipboard().write_text(address.clone()), |_, _| {});
        }))
        .on_action(cx.listener(|this, action: &RemoveParticipant, _, _| {
            if let Some(store) = this.store().cloned() {
                let (chat, address) = (action.chat.clone(), action.address.clone());
                crate::rt::detach(async move { store.remove_participant(&chat, &address).await });
            }
        }))
    }
}

/// Saves in the background what the store hands over.
fn save(update: impl FnOnce(&mut Config) + Send + 'static) {
    tokio::spawn(async move {
        if let Err(error) = messages_core::config::save_config(update).await {
            tracing::warn!("config: not saved: {}", scrub(error));
        }
    });
}

/// `after` is the store the new one replaces: both have the one outbox and the one cache file.
/// The error is for a pairing link that cannot be used.
pub fn build_store(
    config: &Config,
    runtime: tokio::runtime::Handle,
    after: Option<MessagesStore>,
) -> Result<MessagesStore, String> {
    let http = reqwest::Client::new();
    let transport: std::sync::Arc<dyn messages_core::Transport> = if config.demo {
        std::sync::Arc::new(messages_core::demo::DemoTransport::new())
    } else if let Some(server) = config.server.as_ref().filter(|server| petrel::is_petrel(&server.url)) {
        let server = petrel::Server::new(&server.url, &server.password)?;
        let options = petrel::PetrelOptions { server, attachments_dir: messages_core::config::attachments_dir() };
        std::sync::Arc::new(petrel::PetrelTransport::new(options).map_err(petrel::describe)?)
    } else {
        let (url, password) =
            config.server.as_ref().map(|server| (server.url.clone(), server.password.clone())).unwrap_or_default();
        std::sync::Arc::new(messages_core::bluebubbles::BlueBubblesTransport::new(
            messages_core::bluebubbles::BlueBubblesOptions {
                url,
                password,
                attachments_dir: messages_core::config::attachments_dir(),
            },
            http,
        ))
    };
    let cache = if config.demo {
        None
    } else {
        Some(std::sync::Arc::new(messages_core::cache::StateCache::new(&messages_core::config::cache_dir())))
    };
    let on_prefs_change: Option<messages_core::store::PrefsCallback> =
        Some(std::sync::Arc::new(|chats: &std::collections::HashMap<String, messages_core::agent::ChatPrefs>| {
            let chats = chats.clone();
            save(move |config| config.chats = chats);
        }));
    let on_gif_favorites_change: Option<messages_core::store::GifFavoritesCallback> =
        Some(std::sync::Arc::new(|favorites: &std::collections::HashMap<String, messages_core::gifs::GifFavorite>| {
            let favorites = favorites.clone();
            save(move |config| config.gif_favorites = Some(favorites));
        }));
    let on_reaction_counts_change: Option<messages_core::store::ReactionCountsCallback> = (!config.demo).then(|| {
        std::sync::Arc::new(|counts: &std::collections::HashMap<String, u32>| {
            let counts = counts.clone();
            save(move |config| config.keep_reaction_counts(counts));
        }) as _
    });
    let options = StoreOptions {
        reaction_counts: config.reaction_counts.clone(),
        on_reaction_counts_change,
        prefs: config.chats.clone(),
        on_prefs_change,
        gif_favorites: config.gif_favorites.clone().unwrap_or_default(),
        on_gif_favorites_change,
        agent: config.agent.clone(),
        cache,
        after,
        ..Default::default()
    };
    Ok(MessagesStore::new(transport, options, runtime))
}

fn empty_state(status: ConnectionStatus, reason: Option<String>, look: Look) -> AnyElement {
    if look == Look::Adwaita {
        if status == ConnectionStatus::Connecting {
            return v_flex()
                .id("empty-state")
                .size_full()
                .items_center()
                .justify_center()
                .gap_3()
                .child(spinner().label("Connecting"))
                .child(label("Connecting to Your Mac…").secondary())
                .into_any_element();
        }
        if status == ConnectionStatus::Online {
            return status_page("No Conversation Selected")
                .id("empty-state")
                .icon(Icon::Mail)
                .child(button("empty-new", "New Message").primary().on_click(|_, window, cx| {
                    crate::ui::dispatch(window, cx, NewChat);
                }))
                .into_any_element();
        }
    }
    let (title, body) = match status {
        ConnectionStatus::Online => {
            ("No Conversation Selected", "Pick one on the left, or start a new one.".to_owned())
        }
        ConnectionStatus::Connecting => {
            ("Connecting to Your Mac\u{2026}", "Conversations appear once the server answers.".to_owned())
        }
        ConnectionStatus::Offline => (
            "Your Mac Is Not Answering",
            match reason {
                Some(reason) => format!("Retrying. Last attempt: {reason}."),
                None => "Retrying. Check that the server on it is running and reachable.".to_owned(),
            },
        ),
    };
    v_flex()
        .id("empty-state")
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .child(status_page(title).icon(Icon::Mail).description(body))
        .when(status == ConnectionStatus::Online, |col| {
            col.child(button("empty-new", "New Message").on_click(|_, window, cx| {
                crate::ui::dispatch(window, cx, NewChat);
            }))
        })
        .into_any_element()
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::trace::once(&crate::trace::FIRST_RENDER, "first render");
        self.take_back(cx);
        self.sync_toast(cx);
        crate::notify::sync_tray(cx);
        let (status, reason, has_chats, demo) = match self.store() {
            Some(store) => {
                let state = store.state();
                (
                    state.status,
                    state.connection_error.clone(),
                    !state.chats.is_empty(),
                    store.transport().kind() == TransportKind::Demo,
                )
            }
            None => (ConnectionStatus::Connecting, None, false, false),
        };
        let unconfigured = matches!(self.store, StoreStatus::Unconfigured);
        let offline_empty = status == ConnectionStatus::Offline && !has_chats && !demo && self.store().is_some();
        let selected = self.selected();
        let conversation =
            self.store().zip(selected.as_deref()).map(|(s, guid)| conversation_key(&s.state().grouping, guid));
        let on_screen = (conversation, self.new_chat.is_some());
        if self.on_screen != on_screen {
            self.on_screen = on_screen;
            message::dismiss_menus(window.id());
        }
        // The pane opens at its width once; a window opened under 900 pt starts it compact.
        let width = window.viewport_size().width;
        let wide = width <= 0. || width >= 900.;

        let shown = selected.is_some() && self.new_chat.is_none();
        let look = crate::ui::look(cx);
        // Under COMPACT_WIDTH the list and the conversation take turns, as libadwaita's
        // navigation split view collapses and WinUI's list/details pattern stacks: the list
        // fills the window, an open conversation covers it with a back button to return.
        let compact = look != Look::Mac && width > 0. && width < COMPACT_WIDTH;
        let adwaita = look == Look::Adwaita;
        let info = self.info_open && shown;
        let pairing =
            adwaita && (unconfigured || offline_empty || (!has_chats && status == ConnectionStatus::Connecting));
        let details_page = adwaita && info && width > 0. && width < INSPECTOR_MIN_WIDTH;
        let fold_for_info =
            look != Look::Mac && info && width > 0. && width < INSPECTOR_MIN_WIDTH + SIDEBAR_WIDTH_COMPACT;
        let paged = compact && (selected.is_some() || self.new_chat.is_some());
        let list_page = adwaita && compact && !paged && !pairing;
        self.sidebar.update(cx, |sidebar, cx| sidebar.set_page(list_page, cx));
        if self.focus_search && !paged && !fold_for_info && !pairing {
            window.focus("sidebar-search");
            self.focus_search = false;
        }
        let back = || {
            icon_button("back", if look == Look::Fluent { Icon::ArrowLeft } else { Icon::ChevronLeft })
                .tooltip("Back")
                .on_click(|_, _, cx| with_root(cx, |root, cx| root.go_back(cx)))
        };
        // The transcript runs up under the toolbar while nothing sits above it in the content;
        // the conversation then stands over it, avatar over name, as in Messages. WinUI heads
        // the conversation inside the content and GNOME in its header bar, so only macOS does
        // this.
        let under = look == Look::Mac && shown && self.header.read(cx).is_empty(cx);
        let conversation_bar = (look == Look::Fluent && shown).then(|| header::conversation_bar(cx)).flatten();
        let stacked = if under { header::identity(true, true, cx) } else { None };
        let content = if unconfigured || offline_empty {
            self.connect.clone().into_any_element()
        } else if pairing {
            empty_state(status, reason, look)
        } else if details_page {
            self.details.clone().into_any_element()
        } else if list_page {
            self.sidebar.clone().into_any_element()
        } else if let Some(new_chat) = self.new_chat.clone() {
            new_chat.into_any_element()
        } else if selected.is_some() {
            v_flex()
                .size_full()
                .relative()
                .children(conversation_bar)
                .child(self.header.clone())
                .child(page_transition(
                    div().flex_1().min_h_0().child(self.thread.clone()),
                    selected.as_deref().unwrap_or_default(),
                    cx,
                ))
                .child(self.composer.clone())
                .children(stacked.map(|identity| {
                    h_flex()
                        .absolute()
                        .top(px(header::IDENTITY_TOP))
                        .left_0()
                        .right_0()
                        .justify_center()
                        .child(identity)
                }))
                .into_any_element()
        } else if compact {
            // The list fills the window; nothing stands beside it.
            div().into_any_element()
        } else {
            empty_state(status, reason, look)
        };

        // A toast lies over the bottom of the window, where the files of a message have their buttons.
        let problem = self.toast.as_ref().map(|(_, text)| text.clone());
        let beside_files = match &self.new_chat {
            Some(new_chat) => new_chat.read(cx).has_files(cx),
            None => self.composer.read(cx).shows_handed(cx),
        };
        let (problem, toasts) = if beside_files { (problem, None) } else { (None, problem) };
        if let Some(new_chat) = self.new_chat.clone() {
            let others = self.waiting.len();
            new_chat.update(cx, |new_chat, cx| new_chat.set_around(problem.clone(), others, cx));
        }
        self.composer.update(cx, |composer, cx| composer.set_problem(problem, cx));
        let toasts = toasts.map(|text| toast("error", text).timeout(TOAST_FOR));
        let switcher = self.switcher.element(self.store(), cx);
        let bar = match look {
            Look::Mac => {
                // Messages' unified toolbar: compose at the start of the conversation's half, the
                // conversation in the middle, its actions at the end.
                let mut bar = toolbar()
                    .hide_title()
                    .navigation(
                        // A toolbar item: on macOS 26 the toolbar gives it its glass.
                        icon_button("new-chat", Icon::SquarePen)
                            .tooltip("New Message")
                            .on_click(|_, window, cx| crate::ui::dispatch(window, cx, NewChat)),
                    )
                    .flexible_space();
                if !under && let Some(identity) = header::identity(shown, false, cx) {
                    bar = bar.centered_item(identity).flexible_space();
                }
                for item in header::toolbar_items(shown, cx) {
                    bar = bar.item(item);
                }
                bar
            }
            // WinUI's TitleBar: the back button when a page covers the list, the app's icon and
            // name, the search box in the middle.
            Look::Fluent => {
                let mut bar = toolbar().hide_title();
                if paged {
                    bar = bar.item(back());
                }
                bar.item(
                    h_flex()
                        .id("app-title")
                        .gap(px(12.))
                        .pl(px(8.))
                        .items_center()
                        .child(image(app_icon()).size(px(16.)).flex_none())
                        .child(text("Messages").text_size(cx.theme().type_scale.caption)),
                )
                .item(sidebar::Sidebar::search_field(&self.sidebar, cx).w(px(FLUENT_SEARCH)))
            }
            Look::Adwaita if pairing => toolbar().title("Messages"),
            Look::Adwaita if details_page => toolbar().title("Conversation Details").navigation(back()),
            Look::Adwaita => {
                let mut bar = toolbar().hide_title();
                if paged || fold_for_info {
                    bar = bar.navigation(back());
                } else {
                    let compose = icon_button("new-chat", Icon::symbolic("chat-message-new-symbolic", Icon::SquarePen))
                        .tooltip("New Message (Ctrl+N)")
                        .on_click(|_, window, cx| crate::ui::dispatch(window, cx, NewChat));
                    let search = sidebar::Sidebar::search_field(&self.sidebar, cx).w_full();
                    let title = label("Messages").font_weight(FontWeight::BOLD);
                    bar = if list_page {
                        bar.item(compose).centered_item(title).item(search).item(primary_menu())
                    } else {
                        bar.leading(compose)
                            .flexible_space()
                            .leading(title)
                            .flexible_space()
                            .leading(search)
                            .leading(primary_menu())
                    };
                }
                if let Some(new_chat) = &self.new_chat {
                    bar = bar.centered_item(label("New Message").font_weight(FontWeight::BOLD));
                    // Back leaves one that was never sent, and keeps one that was.
                    if !compact || self.unstarted.is_some() {
                        let new_chat = new_chat.read(cx);
                        let cancel = button("new-chat-cancel", new_chat.cancel_label()).disabled(new_chat.busy);
                        bar = bar.item(cancel.on_click(|_, _, cx| {
                            with_root(cx, |root, cx| root.cancel_new_chat(cx));
                        }));
                    }
                }
                if let Some(identity) = header::identity(shown, false, cx) {
                    bar = bar.centered_item(identity);
                }
                for item in header::toolbar_items(shown, cx) {
                    bar = bar.item(item);
                }
                if shown && let Some(chat) = self.selected_chat() {
                    bar = bar.item(header::conversation_menu(&chat));
                }
                bar
            }
        };
        let mut root = scaffold();
        if under {
            // Messages' band reaches to the name capsule's foot, 6 pt below it as the avatar sits
            // 6 pt under the window's top.
            root = root.content_under_toolbar().toolbar_extension(28.).content_edge_on_hover();
        }
        let root = root
            .toolbar(bar)
            .when(!list_page && !pairing, |root| {
                root.sidebar(
                    sidebar()
                        .collapsed(paged || fold_for_info)
                        .width(px(if compact {
                            width
                        } else if wide && !(adwaita && info && width < SIDEBAR_WIDTH + INSPECTOR_MIN_WIDTH) {
                            SIDEBAR_WIDTH
                        } else {
                            SIDEBAR_WIDTH_COMPACT
                        }))
                        // GPUI folds the sidebar below its minimum plus 360 pt, even when expanded.
                        .min_w(px(if adwaita { COMPACT_WIDTH - 360. } else { SIDEBAR_WIDTH_COMPACT }))
                        // The list scrolls under the toolbar and the search field (52 pt of toolbar,
                        // then the band down to sidebar::SIDEBAR_BAND).
                        .when(look == Look::Mac, |pane| {
                            pane.under_toolbar().toolbar_extension(sidebar::SIDEBAR_BAND - 52.)
                        })
                        .child(self.sidebar.clone()),
                )
            })
            .content(content)
            .when(!details_page, |root| {
                root.inspector(
                    inspector()
                        .width(px(INFO_WIDTH))
                        .collapsed(!info)
                        .on_collapse_change(
                            cx.listener(|this, e: &PaneCollapsed, _, cx| this.set_info(!e.collapsed, cx)),
                        )
                        .child(self.details.clone()),
                )
            })
            .on_action(nd::hud::frame_hud_toggle(&self.hud));
        let overlay = div().size_full().child(switcher).child(self.hud.clone()).child(
            toast_overlay("toasts")
                .toasts(toasts)
                .on_dismiss(cx.listener(|this, _: &ToastDismissed, _, cx| this.clear_toast(cx))),
        );
        let root = root.overlay(overlay);
        // Dispatch starts at the outermost element when a page change removes the focused field.
        if adwaita {
            let root_id = cx.entity_id();
            let details = self.details.entity_id();
            let frame = adwaita_window(root).on_resize(move |_, _, cx| {
                cx.notify(root_id);
                cx.notify(details);
            });
            self.actions(frame, pairing, cx).into_any_element()
        } else {
            self.actions(root, pairing, cx).into_any_element()
        }
    }
}

/// libadwaita's primary menu at the end of the sidebar's header bar.
fn primary_menu() -> AnyElement {
    menu_button("primary-menu", Icon::Menu, |menu, _, _| primary_items(menu))
        .tooltip("Main Menu (F10)")
        .into_any_element()
}

fn primary_items(menu: ContextMenu) -> ContextMenu {
    menu.item("Go to Conversation…", OpenSwitcher)
        .separator()
        .item("Preferences", OpenSettings)
        .item("Report an Issue…", ReportIssue)
}

/// The app's icon, as WinUI's title bar shows it beside the name.
fn app_icon() -> ImageSource {
    static ICON: &[u8] = include_bytes!("../../../packaging/linux/dev.formalsnake.messages.png");
    ImageSource::bytes("app-icon", ICON.to_vec())
}

/// WinUI brings in each new page with a short rise.
fn page_transition(page: Div, chat: &str, cx: &App) -> AnyElement {
    if crate::ui::look(cx) != Look::Fluent {
        return page.into_any_element();
    }
    let theme = cx.theme();
    let curve = nd::prelude::Curve::Bezier(0., 0., 0., 1.);
    page.id(format!("page-{chat}"))
        .animate(nd::prelude::Animation::timed(theme.motion.normal, curve))
        .enter_from(|pose| nd::prelude::Pose { opacity: Some(0.), offset: Some((0., 12.)), ..pose })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use messages_core::agent::AgentConfig;
    use messages_core::config::ServerConfig;
    use nd::theme::{Preset, ThemeRegistry, ThemeState};

    #[test]
    fn another_agent_token_reaches_the_running_store_and_starts_no_other() {
        let agent = |token: &str| Some(AgentConfig { url: "http://127.0.0.1:1".into(), token: token.into() });
        let server = |url: &str, password: &str, token: &str| Config {
            server: Some(ServerConfig { url: url.into(), password: password.into() }),
            agent: agent(token),
            ..Config::default()
        };
        let key = connection_key(&server("http://mac:1234", "p", "old"));
        assert_eq!(connection_key(&server("http://mac:1234", "p", "new")), key);
        assert_ne!(connection_key(&server("http://mac:1234", "q", "old")), key);
        assert_ne!(connection_key(&server("http://other:1234", "p", "old")), key);

        let mut app = nd::test::TestApp::new();
        app.set_global(ThemeState(ThemeRegistry::new(Preset::Adwaita)));
        Bridge::install(&mut app);
        let demo = |token: &str| Config { demo: true, agent: agent(token), ..Config::default() };
        let store = build_store(&demo("old"), crate::rt::handle(), None).unwrap();
        let running = store.clone();
        let window = app.open_window(nd::test::Size { width: 800., height: 600. }, |window, cx| {
            cx.new(|cx| Root::with_store(demo("old"), store, window, cx))
        });
        window.root().update(&mut app, |root, cx| root.apply_config(demo("new"), cx));
        let root = window.root().read(&app);
        assert!(std::sync::Arc::ptr_eq(root.store().unwrap().transport(), running.transport()));
        assert_eq!(running.agent().unwrap().config().token, "new");
    }

    #[test]
    fn a_file_needs_an_open_conversation() {
        use nd::system::SystemEvent;
        let mut app = nd::test::TestApp::new();
        app.set_global(ThemeState(ThemeRegistry::new(Preset::Adwaita)));
        Bridge::install(&mut app);
        let window = app.open_window(nd::test::Size { width: 800., height: 600. }, |window, cx| {
            cx.new(|cx| Root::with_config(Some(Config::default()), window, cx))
        });
        let root = window.root().clone();
        let paths = vec![std::path::PathBuf::from("notes.txt")];
        let opened = SystemEvent::OpenFiles(paths.clone());
        let dropped = SystemEvent::FileDrop { window: window.id(), paths, position: None };
        let staged = |app: &App| root.read(app).composer.read(app).draft.attachments.len();
        let demo = Config { demo: true, ..Config::default() };
        let store = build_store(&demo, crate::rt::handle(), None).unwrap();
        crate::rt::handle().block_on(store.start());
        crate::rt::handle().block_on(store.select_chat(None));
        let ready = StoreStatus::Ready { store: store.clone(), key: "demo".into() };
        for status in [StoreStatus::Unconfigured, StoreStatus::Loading, ready] {
            root.update(&mut app, |root, _| root.store = status);
            for event in [&opened, &dropped] {
                root.update(&mut app, |root, cx| root.clear_toast(cx));
                crate::notify::event(event, &mut app);
                root.update(&mut app, |_, cx| cx.notify());
                app.run_until_idle();
                let toast = root.read(&app).toast.as_ref().map(|(_, text)| text.to_string());
                assert_eq!(toast.as_deref(), Some("Open a conversation first, then attach files"));
                assert_eq!(staged(&app), 0);
            }
        }

        root.update(&mut app, |root, cx| root.clear_toast(cx));
        crate::bridge::set_store(&mut app, store.clone());
        let chat = store.state().chats[0].guid.clone();
        crate::rt::handle().block_on(store.select_chat(Some(&chat)));
        for event in [&opened, &dropped] {
            crate::notify::event(event, &mut app);
        }
        root.update(&mut app, |root, cx| root.composer.update(cx, |_, cx| cx.notify()));
        app.run_until_idle();
        assert_eq!(staged(&app), 2);
        assert!(root.read(&app).toast.is_none());
    }

    #[test]
    fn search_does_not_wait_for_a_server_connection() {
        let mut app = nd::test::TestApp::new();
        app.set_global(ThemeState(ThemeRegistry::new(Preset::Adwaita)));
        Bridge::install(&mut app);
        let window = app.open_window(nd::test::Size { width: 800., height: 600. }, |window, cx| {
            cx.new(|cx| Root::with_config(Some(Config::default()), window, cx))
        });
        for status in [StoreStatus::Unconfigured, StoreStatus::Loading] {
            window.root().update(&mut app, |root, cx| {
                root.store = status;
                cx.notify();
            });
            app.run_until_idle();
            assert!(app.dispatch_action(window.id(), &FocusSearch));
            assert!(!window.root().read(&app).focus_search);
        }
    }
}
