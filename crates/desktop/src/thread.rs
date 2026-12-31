//! The open conversation as nd's virtual list, bottom-aligned and following the tail. The list
//! keeps its position as an anchor (row key plus offset), so older pages prepend without a
//! jump, a row that grows once its picture loads pushes nothing out of reach, and a jump to a
//! message is `scroll_to` with an offset. Rows are versioned by what they show: a tapback
//! re-renders one row.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use messages_core::assistant::CanaryLlmClient;
use messages_core::config::attachments_dir;
use messages_core::conversations::{
    conversation_focus, conversation_handles, conversation_has_older, conversation_key, conversation_loading,
    conversation_messages, conversation_typing,
};
use messages_core::private::{scrub, tag};
use messages_core::{Chat, ConnectionStatus, FocusStatus, Handle, Message, MessagesStore, Service, handle_name};
use nd::core::WindowId;
use nd::prelude::*;
use nd::preview::{Data, PosterTask};
use nd::system::{AudioEvent, AudioState, PlayOptions, Player, PlayerId, System, SystemEvent};

use crate::actions::*;
use crate::bridge::{self, Bridge, Topic};
use crate::message::{self, Kind, Media, Poster, Quote, RowProps, Translation};
use crate::rows::{BuildOptions, MessageRowData, Row, build_rows};
use crate::ui;

const TYPING_STEP: Duration = Duration::from_millis(400);
const HIGHLIGHT_FOR: Duration = Duration::from_millis(2200);
/// A jump leaves this much room above the message.
const JUMP_OFFSET: f32 = -96.;
/// Pages a jump loads at most looking for its message.
const JUMP_PAGES: usize = 12;
/// A row dated after the thread opened fades in; everything older paints at once. The slack
/// covers the Mac's clock running a little behind this one.
const ENTER_SLACK_MS: i64 = 5000;
/// How long after its first render a new row still mounts with the fade.
const ENTER_WINDOW: f64 = 0.4;
const ENTER: Duration = Duration::from_millis(180);
/// How far a message is pulled to the right for letting go to reply to it.
const REPLY_AT: f32 = 64.;
/// Where in a video its poster is from: the first frame is often black.
const POSTER_AT: Duration = Duration::from_millis(500);
/// The longest side of a poster: the box it shows in, on a screen of twice the scale.
const POSTER_SIDE: u32 = message::MEDIA_MAX_HEIGHT * 2;
const POSTERS_AT_ONCE: usize = 3;

#[derive(Clone)]
pub struct Assistant {
    pub client: Arc<CanaryLlmClient>,
    pub language: String,
}

/// How something done with an attachment went, with what to tell the user when it failed.
pub type Done = Result<(), String>;

/// One list row.
#[derive(Clone)]
pub enum Slot {
    Caption { text: String, strong: usize },
    Message { data: MessageRowData, props: Box<RowProps> },
    Typing,
}

/// A message to show once the thread holds it: the search result path.
#[derive(Default)]
struct PendingJump(std::cell::RefCell<Option<(String, String)>>);

/// Opens `chat_guid` at `message_guid` once the thread shows it. The caller selects the chat.
pub fn request_jump(chat_guid: &str, message_guid: &str, cx: &mut App) {
    if !cx.has_global::<PendingJump>() {
        cx.set_global(PendingJump::default());
    }
    cx.global::<PendingJump>().0.replace(Some((chat_guid.to_owned(), message_guid.to_owned())));
    if let Some(thread) = cx.try_global::<ThreadHost>().and_then(|h| h.0.upgrade()) {
        thread.update(cx, |_, cx| cx.notify());
    }
}

struct ThreadHost(WeakEntity<Thread>);

pub struct Thread {
    list: ListState<String>,
    width: Option<f32>,
    slots: Rc<std::cell::RefCell<HashMap<String, Slot>>>,
    watched: HashSet<Topic>,
    primary: Option<String>,
    list_key: Option<String>,
    chat: Option<Arc<Chat>>,
    typing_who: Option<Handle>,
    is_group: bool,
    /// Which of the typing bubble's dots is lit; stepped while the bubble shows.
    lit: usize,
    typing_timer: bool,
    empty: bool,
    loading_empty: bool,
    media: Media,
    /// The posters under way, by attachment guid. Without a task while the disk is read or written.
    poster_tasks: HashMap<String, Option<PosterTask>>,
    translations: HashMap<String, Translation>,
    highlight: Option<String>,
    pending_jump: Option<String>,
    /// The root of the reply thread shown instead of the conversation.
    thread_for: Option<String>,
    viewer: Option<Entity<crate::viewer::Viewer>>,
    assistant: Option<Assistant>,
    assistant_loaded: bool,
    requested_older: bool,
    /// When the open conversation was opened (`now_ms`), and the row keys it has shown.
    opened_at: i64,
    known: HashSet<String>,
    /// New rows that fade in, with the frame time they first rendered at.
    entering: HashMap<String, Option<f64>>,
    /// The row under the pointer.
    hovered: Option<String>,
    system: System,
    /// Plays `media.playing`.
    player: Option<Player>,
    hears_audio: bool,
}

impl Thread {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        for topic in [Topic::Selection, Topic::Connection, Topic::Focus, Topic::Contacts, Topic::ChatList] {
            Bridge::watch(cx, topic, &weak);
        }
        cx.set_global(ThreadHost(weak));
        Self {
            list: ListState::new(cx).alignment(Alignment::Bottom).follow(Follow::Tail).estimated_row_height(px(44.)),
            width: None,
            slots: Rc::default(),
            watched: HashSet::new(),
            primary: None,
            list_key: None,
            chat: None,
            typing_who: None,
            is_group: false,
            lit: 0,
            typing_timer: false,
            empty: false,
            loading_empty: false,
            media: Media::default(),
            poster_tasks: HashMap::new(),
            translations: HashMap::new(),
            highlight: None,
            pending_jump: None,
            thread_for: None,
            viewer: None,
            assistant: None,
            assistant_loaded: false,
            requested_older: false,
            opened_at: 0,
            known: HashSet::new(),
            entering: HashMap::new(),
            hovered: None,
            system: nd::system::system(),
            player: None,
            hears_audio: false,
        }
    }

    pub fn media(&self) -> &Media {
        &self.media
    }

    #[cfg(test)]
    pub fn set_media(&mut self, media: Media) {
        self.media = media;
    }

    /// The list, for tests and the switcher: its keys and scroll state.
    pub fn list(&self) -> &ListState<String> {
        &self.list
    }

    fn watch(&mut self, topic: Topic, cx: &mut Context<Self>) {
        if self.watched.insert(topic.clone()) {
            {
                let weak = cx.weak_entity();
                Bridge::watch(cx, topic, &weak);
            }
        }
    }

    fn unwatch_chat(&mut self, guid: &str, cx: &mut Context<Self>) {
        for topic in [Topic::Thread(guid.to_owned()), Topic::Typing(guid.to_owned()), Topic::Chat(guid.to_owned())] {
            if self.watched.remove(&topic) {
                {
                    let id = cx.entity_id();
                    Bridge::unwatch(cx, &topic, id);
                }
            }
        }
    }

    fn load_assistant(&mut self, cx: &mut Context<Self>) {
        self.assistant_loaded = true;
        let Some(llm) = bridge::config(cx).and_then(|c| c.canaryllm.clone()).filter(|llm| !llm.api_key.is_empty())
        else {
            return;
        };
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move {
                let language = messages_core::assistant::translation_language(llm.language.as_deref()).await;
                let client = CanaryLlmClient::new(llm.api_key, llm.model, None, reqwest::Client::new());
                Assistant { client: Arc::new(client), language }
            },
            |this, assistant, cx| {
                this.assistant = Some(assistant);
                cx.notify();
            },
        );
    }

    pub fn assistant(&self) -> Option<Assistant> {
        self.assistant.clone()
    }

    /// Reads what the rows depend on and hands the list its keys; the list re-renders only
    /// rows whose version moved.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(store) = bridge::store(cx) else { return };
        let (guid, chat, messages, key, typing, loading, online, capabilities, focus) = {
            let state = store.state();
            let Some(guid) = state.selected_chat.clone() else {
                drop(state);
                if let Some(previous) = self.primary.take() {
                    self.unwatch_chat(&previous, cx);
                }
                self.chat = None;
                self.fetch_posters(&[], cx);
                self.list.set_items_versioned(Vec::new(), cx);
                return;
            };
            let chat = state.chat(&guid).cloned();
            let focus = (conversation_focus(&state, &guid) == FocusStatus::Silenced)
                .then(|| conversation_handles(&state, &guid).first().map(|h| handle_name(h).to_owned()))
                .flatten();
            (
                guid.clone(),
                chat,
                conversation_messages(&state, &guid),
                conversation_key(&state.grouping, &guid),
                conversation_typing(&state, &guid),
                conversation_loading(&state, &guid),
                state.status == ConnectionStatus::Online,
                state.capabilities,
                focus,
            )
        };
        if let Some(previous) = self.primary.clone().filter(|p| *p != guid) {
            self.unwatch_chat(&previous, cx);
        }
        for topic in [Topic::Thread(guid.clone()), Topic::Typing(guid.clone()), Topic::Chat(guid.clone())] {
            self.watch(topic, cx);
        }
        let reset = self.list_key.as_deref() != Some(key.as_str());
        if reset {
            self.list_key = Some(key);
            self.thread_for = None;
            self.highlight = None;
            self.pending_jump = None;
            self.translations.clear();
            self.requested_older = false;
            self.opened_at = ui::now_ms();
            self.known.clear();
            self.media.compact_attachments.clear();
            self.entering.clear();
            self.hovered = None;
        }
        let is_group = chat.as_ref().is_some_and(|chat| chat.is_group);
        self.is_group = is_group;
        self.typing_who = chat.as_ref().and_then(|chat| chat.participants.first().cloned());
        self.fetch_media(&store, &messages, cx);
        let props = PropsInput {
            primary: guid.clone(),
            is_group,
            capabilities,
            assistant: self.assistant.is_some(),
            // Only under libadwaita is a conversation ever narrower than its pictures.
            width: self.width.filter(|_| ui::look(cx) == ui::Look::Adwaita),
        };
        let rows: Vec<Row> = match self.thread_for.clone() {
            Some(root) => reply_rows(&messages, &root, is_group),
            None => build_rows(
                &messages,
                &BuildOptions {
                    is_group,
                    typing,
                    loading: loading && !messages.is_empty(),
                    online,
                    silenced_by: focus.as_deref(),
                    now: ui::now_ms(),
                },
            ),
        };
        let slots = self.slots_for(&rows, &messages, &props);
        if self.thread_for.is_none() {
            let primed = !self.known.is_empty();
            for (key, slot) in &slots {
                if self.known.insert(key.clone())
                    && primed
                    && let Slot::Message { data, .. } = slot
                    && data.message.date > self.opened_at - ENTER_SLACK_MS
                {
                    self.entering.insert(key.clone(), None);
                }
            }
        }
        let videos = self.rendered_videos(&slots);
        self.fetch_posters(&videos, cx);
        let mut keyed = Vec::with_capacity(slots.len());
        let mut map = HashMap::with_capacity(slots.len());
        for (key, slot) in slots {
            keyed.push((key.clone(), version(&slot, &self.media)));
            map.insert(key, slot);
        }
        *self.slots.borrow_mut() = map;
        self.empty = messages.is_empty() && !loading;
        self.loading_empty = messages.is_empty() && loading;
        self.primary = Some(guid);
        self.chat = chat;
        self.list.set_items_versioned(keyed, cx);
        if reset {
            self.list.scroll_to_end(cx);
        }
        self.typing_tick(typing && self.thread_for.is_none(), cx);
        if let Some(target) = self.pending_jump.clone()
            && self.scroll_to(&target, cx)
        {
            self.pending_jump = None;
        }
    }

    fn slots_for(&self, rows: &[Row], messages: &[Arc<Message>], input: &PropsInput) -> Vec<(String, Slot)> {
        let by_guid: HashMap<&str, &Arc<Message>> = messages.iter().map(|m| (m.guid.as_str(), m)).collect();
        let mut reply_counts: HashMap<&str, usize> = HashMap::new();
        if self.thread_for.is_none() {
            for message in messages {
                if let Some(target) = message.reply_to.as_deref() {
                    *reply_counts.entry(target).or_default() += 1;
                }
            }
        }
        rows.iter()
            .map(|row| match row {
                Row::Separator { key, label } => {
                    let strong = message::separator_day(label).len();
                    (key.clone(), Slot::Caption { text: label.clone(), strong })
                }
                Row::Event { key, text } => (key.clone(), Slot::Caption { text: text.clone(), strong: 0 }),
                Row::Loading => {
                    ("loading".to_owned(), Slot::Caption { text: "Loading earlier messages\u{2026}".into(), strong: 0 })
                }
                Row::Typing => ("typing".to_owned(), Slot::Typing),
                Row::Message(data) => {
                    let message = &data.message;
                    let quote = message.reply_to.as_deref().filter(|_| data.show_quote).map(|target| {
                        let original = by_guid.get(target);
                        let who = match original {
                            Some(original) if original.from_me => "You".to_owned(),
                            Some(original) => {
                                original.sender.as_ref().map(|s| handle_name(s).to_owned()).unwrap_or_default()
                            }
                            None => "Earlier message".to_owned(),
                        };
                        let body = match original {
                            Some(original) if !original.text.is_empty() => original.text.clone(),
                            Some(original) if original.attachment_pending || !original.attachments.is_empty() => {
                                "Attachment".to_owned()
                            }
                            Some(_) => String::new(),
                            None => "Click to load it".to_owned(),
                        };
                        Quote { target: target.to_owned(), who, body }
                    });
                    let count = reply_counts.get(message.guid.as_str()).copied().unwrap_or(0);
                    let props = RowProps {
                        primary: input.primary.clone(),
                        is_group: input.is_group,
                        max_width: message::media_width(input.width, input.is_group && !message.from_me),
                        capabilities: input.capabilities,
                        assistant: input.assistant,
                        quote,
                        replies: match count {
                            0 => None,
                            1 => Some("1 reply".into()),
                            n => Some(format!("{n} replies")),
                        },
                        highlighted: self.highlight.as_deref() == Some(message.guid.as_str()),
                        translation: self.translations.get(&message.guid).cloned(),
                        hovered: self.hovered.as_deref() == Some(data.key.as_str()),
                    };
                    (data.key.clone(), Slot::Message { data: data.clone(), props: Box::new(props) })
                }
            })
            .collect()
    }

    /// Starts the downloads the last messages need: pictures up to 25 MB and videos up to 60 MB
    /// fetch on their own, stickers always.
    fn fetch_media(&mut self, store: &MessagesStore, messages: &[Arc<Message>], cx: &mut Context<Self>) {
        for message in messages.iter().rev().take(200) {
            for attachment in message.attachments.iter().filter(|a| !a.hidden) {
                let kind = message::kind_of(message, attachment);
                let wants = attachment.local_path.is_none()
                    && match kind {
                        Kind::Sticker => true,
                        Kind::Image => attachment.bytes <= message::AUTO_DOWNLOAD_BYTES,
                        Kind::Video => attachment.bytes <= message::AUTO_DOWNLOAD_VIDEO_BYTES,
                        Kind::Audio | Kind::File => false,
                    };
                if wants
                    && !self.media.fetching.contains(&attachment.guid)
                    && !self.media.failed.contains(&attachment.guid)
                {
                    self.fetch(store, message, attachment, cx);
                }
            }
        }
    }

    /// The videos of the rows the list has rendered, whose files are here.
    fn rendered_videos(&self, slots: &[(String, Slot)]) -> Vec<(String, PathBuf)> {
        let rendered: HashSet<String> = self.list.rendered().into_iter().collect();
        let messages = slots.iter().filter_map(|(key, slot)| match slot {
            Slot::Message { data, .. } if rendered.contains(key) => Some(&data.message),
            _ => None,
        });
        messages
            .flat_map(|m| m.attachments.iter().filter(|a| !a.hidden && message::kind_of(m, a) == Kind::Video))
            .filter_map(|a| Some((a.guid.clone(), a.local_path.clone()?)))
            .collect()
    }

    /// Gets the posters of `videos`, a few at a time, and gives up those of any other video. The
    /// thread renders again as rows come and go and as each poster ends, which gets the next.
    fn fetch_posters(&mut self, videos: &[(String, PathBuf)], cx: &mut Context<Self>) {
        let is_shown = |guid: &String| videos.iter().any(|(shown, _)| shown == guid);
        self.poster_tasks.retain(|guid, _| is_shown(guid));
        self.media.posters.retain(|guid, poster| match poster {
            Poster::Here(_) | Poster::Missing { may_pass: false } => true,
            Poster::Wanted | Poster::Missing { may_pass: true } => is_shown(guid),
        });
        for (guid, video) in videos {
            if self.media.posters.get(guid).is_some_and(|poster| *poster != Poster::Wanted) {
                continue;
            }
            self.media.posters.insert(guid.clone(), Poster::Wanted);
            if self.poster_tasks.len() >= POSTERS_AT_ONCE || self.poster_tasks.contains_key(guid) {
                continue;
            }
            self.poster_tasks.insert(guid.clone(), None);
            let (guid, video) = (guid.clone(), video.clone());
            let kept = messages_core::media::kept_poster(&attachments_dir(), &guid);
            crate::rt::spawn_for(cx.weak_entity(), kept, move |this, kept, cx| match kept {
                Some(path) => this.poster_over(&guid, Poster::Here(path), cx),
                None => this.take_poster(guid, video, cx),
            });
        }
    }

    /// nd decodes the video in its sandboxed helper.
    fn take_poster(&mut self, guid: String, video: PathBuf, cx: &mut Context<Self>) {
        // It scrolled away, or another request of it is further already.
        let Some(None) = self.poster_tasks.get(&guid) else { return };
        let (weak, of) = (cx.weak_entity(), guid.clone());
        let task = nd::preview::poster(Data::Path(video), POSTER_AT, POSTER_SIDE, move |poster, cx| {
            weak.update(cx, |this, cx| match poster {
                Ok(poster) => {
                    this.poster_tasks.insert(of.clone(), None);
                    let kept = messages_core::media::keep_poster(
                        &attachments_dir(),
                        &of,
                        (poster.width, poster.height),
                        poster.rgba.clone(),
                    );
                    crate::rt::spawn_for(cx.weak_entity(), kept, move |this, kept, cx| {
                        let poster = match kept {
                            Ok(kept) => {
                                this.media.posters.retain(
                                    |_, poster| !matches!(poster, Poster::Here(path) if kept.gone.contains(path)),
                                );
                                Poster::Here(kept.path)
                            }
                            Err(error) => {
                                tracing::warn!("poster of {}: {}", tag(&of), scrub(&error));
                                Poster::Missing { may_pass: true }
                            }
                        };
                        this.poster_over(&of, poster, cx);
                    });
                }
                Err(trouble) => {
                    tracing::warn!("poster of {}: {trouble:?}", tag(&of));
                    this.poster_over(&of, Poster::Missing { may_pass: trouble.may_pass() }, cx);
                }
            });
        });
        self.poster_tasks.insert(guid, Some(task));
    }

    fn poster_over(&mut self, guid: &str, poster: Poster, cx: &mut Context<Self>) {
        self.poster_tasks.remove(guid);
        self.media.posters.insert(guid.to_owned(), poster);
        cx.notify();
    }

    fn fetch(
        &mut self,
        store: &MessagesStore,
        message: &Message,
        attachment: &messages_core::Attachment,
        cx: &mut Context<Self>,
    ) {
        self.media.fetching.insert(attachment.guid.clone());
        let store = store.clone();
        let (chat, guid, attachment_guid) = (message.chat_guid.clone(), message.guid.clone(), attachment.guid.clone());
        let (name, mime) = (attachment.name.clone(), attachment.mime.clone());
        let key = attachment_guid.clone();
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move { store.attachment_src(&chat, &guid, &attachment_guid, &name, Some(&mime)).await.is_ok() },
            move |this, ok, cx| {
                this.media.fetching.remove(&key);
                if !ok {
                    this.media.failed.insert(key);
                }
                cx.notify();
            },
        );
    }

    /// Runs `then` with the attachment's file, downloading it first when it is not on disk. The
    /// bubble shows the download, and its error if it fails.
    fn with_local(
        &mut self,
        reference: &AttachmentRef,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, String, &mut Context<Self>) + 'static,
    ) {
        let Some(store) = bridge::store(cx) else { return };
        let Some(attachment) = store
            .state()
            .find_message(&reference.at.chat, &reference.at.message)
            .and_then(|m| m.attachments.iter().find(|a| a.guid == reference.attachment).cloned())
        else {
            return;
        };
        if let Some(path) = attachment.local_path.clone().filter(|p| !p.to_string_lossy().starts_with("data:")) {
            then(self, path, attachment.mime.clone(), cx);
            return;
        }
        let (chat, message) = (reference.at.chat.clone(), reference.at.message.clone());
        let mime = attachment.mime.clone();
        let fetch_mime = mime.clone();
        let key = attachment.guid.clone();
        self.media.failed.remove(&key);
        self.media.errors.remove(&key);
        self.media.fetching.insert(key.clone());
        cx.notify();
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move {
                store.attachment_src(&chat, &message, &attachment.guid, &attachment.name, Some(&fetch_mime)).await
            },
            move |this, path, cx| {
                this.media.fetching.remove(&key);
                match path {
                    Ok(path) => then(this, path, mime, cx),
                    Err(error) => {
                        tracing::warn!("attachment {}: {}", tag(&key), scrub(&error));
                        this.media.failed.insert(key.clone());
                        this.media.errors.insert(key, format!("Could not download: {error}"));
                    }
                }
                cx.notify();
            },
        );
    }

    fn attachment_error(&mut self, guid: String, error: String, cx: &mut Context<Self>) {
        tracing::warn!("attachment {}: {}", tag(&guid), scrub(&error));
        self.media.errors.insert(guid, error);
        cx.notify();
    }

    /// Shows on the attachment that something done with it failed, and tells who asked for it.
    pub fn report(&mut self, guid: String, outcome: Done, cx: &mut Context<Self>, done: impl FnOnce(Done, &mut App)) {
        match &outcome {
            Ok(()) => {
                if self.media.errors.remove(&guid).is_some() {
                    cx.notify();
                }
            }
            Err(error) => self.attachment_error(guid, error.clone(), cx),
        }
        done(outcome, cx);
    }

    /// Opens the attachment in its app. `done` hears whether that worked, once the file is here: a
    /// download that failed shows on the attachment.
    pub fn open_attachment(
        &mut self,
        reference: &AttachmentRef,
        cx: &mut Context<Self>,
        done: impl FnOnce(Done, &mut App) + 'static,
    ) {
        let guid = reference.attachment.clone();
        self.with_local(reference, cx, move |this, path, _, cx| {
            let opened = this.system.shell().open_path(&path).map_err(|error| format!("Could not open: {error}"));
            this.report(guid, opened, cx, done);
        });
    }

    /// Copies the attachment where the user picks, downloading it first when it is not here.
    /// `done` as for [`Self::open_attachment`], and not at all when nothing is picked.
    pub fn save_attachment(
        &mut self,
        reference: &AttachmentRef,
        window: WindowId,
        cx: &mut Context<Self>,
        done: impl FnOnce(Done, &mut App) + 'static,
    ) {
        let Some(name) = bridge::store(cx).and_then(|store| {
            store
                .state()
                .find_message(&reference.at.chat, &reference.at.message)
                .and_then(|m| m.attachments.iter().find(|a| a.guid == reference.attachment).map(|a| a.name.clone()))
        }) else {
            return;
        };
        let reference = reference.clone();
        let weak = cx.weak_entity();
        let dialog = SaveDialog::new().title("Save Attachment").file_name(name);
        nd::chrome::save_dialog(cx, window, dialog, move |to, cx| {
            let Some(to) = to else { return };
            weak.update(cx, |this, cx| {
                let guid = reference.attachment.clone();
                this.with_local(&reference, cx, move |_, from, _, cx| {
                    crate::rt::spawn_for(
                        cx.weak_entity(),
                        async move { std::fs::copy(&from, &to).map(drop) },
                        move |this, copied, cx| {
                            let saved = copied.map_err(|error| format!("Could not save: {error}"));
                            this.report(guid, saved, cx, done);
                        },
                    );
                });
            });
        });
    }

    /// Plays a voice note, or stops it when it is the one that plays.
    pub fn toggle_audio(&mut self, reference: &AttachmentRef, cx: &mut Context<Self>) {
        let playing = self.media.playing.take();
        if let Some(player) = self.player.take() {
            drop(player.stop());
            cx.notify();
        }
        if playing.as_ref() == Some(&reference.attachment) {
            return;
        }
        let guid = reference.attachment.clone();
        self.with_local(reference, cx, move |this, path, _, cx| this.play_audio(guid, path, cx));
    }

    /// nd's player opens only a file that is a recording, with the common decoders alone.
    fn play_audio(&mut self, guid: String, path: PathBuf, cx: &mut Context<Self>) {
        if let Some(before) = self.player.take() {
            drop(before.stop());
        }
        if !std::mem::replace(&mut self.hears_audio, true) {
            let weak = cx.weak_entity();
            nd::system::on_event(&self.system, move |event, cx| {
                let SystemEvent::Audio { player, event: AudioEvent::State { state, .. } } = event else {
                    return;
                };
                let failed = match state {
                    AudioState::Ended | AudioState::Stopped => false,
                    AudioState::Error => true,
                    AudioState::Playing | AudioState::Paused => return,
                };
                weak.update(cx, |this, cx| this.audio_over(*player, failed, cx));
            });
        }
        let (player, started) = self.system.audio().play(PlayOptions::path(path));
        let (weak, id) = (cx.weak_entity(), player.id());
        self.player = Some(player);
        self.media.errors.remove(&guid);
        self.media.unplayable.remove(&guid);
        self.media.playing = Some(guid);
        nd::system::spawn(started, move |started, cx| {
            if started.is_err() {
                weak.update(cx, |this, cx| this.audio_over(id, true, cx));
            }
        });
        cx.notify();
    }

    /// The player `id` came to its end, or `failed`. One stopped for another is no longer known.
    fn audio_over(&mut self, id: PlayerId, failed: bool, cx: &mut Context<Self>) {
        let Some(player) = self.player.take_if(|player| player.id() == id) else { return };
        drop(player.stop());
        if let Some(guid) = self.media.playing.take().filter(|_| failed) {
            tracing::warn!("voice note {}: the player refused it", tag(&guid));
            self.media.unplayable.insert(guid);
        }
        cx.notify();
    }

    /// Puts the attachment on the clipboard. `done` as for [`Self::open_attachment`].
    pub fn copy_attachment(
        &mut self,
        reference: &AttachmentRef,
        cx: &mut Context<Self>,
        done: impl FnOnce(Done, &mut App) + 'static,
    ) {
        let guid = reference.attachment.clone();
        self.with_local(reference, cx, |_, path, mime, cx| {
            let mime = if mime.is_empty() { mime_guess(&path) } else { mime };
            crate::rt::spawn_for(
                cx.weak_entity(),
                async move { messages_core::clipboard::copy_file(&path, &mime).await },
                move |this, copied, cx| {
                    let copied = copied.map_err(|error| format!("Could not copy: {error}"));
                    this.report(guid, copied, cx, done);
                },
            );
        });
    }

    /// Fetches an attachment the thread left for a click (over the size it downloads alone).
    pub fn download(&mut self, reference: &AttachmentRef, cx: &mut Context<Self>) {
        self.with_local(reference, cx, |_, _, _, _| {});
    }

    /// A voice note to text through CanaryLLM, shown under the note.
    pub fn transcribe(&mut self, reference: &AttachmentRef, cx: &mut Context<Self>) {
        let Some(assistant) = self.assistant.clone() else { return };
        if self.media.transcripts.get(&reference.attachment) == Some(&Translation::Loading) {
            return;
        }
        let key = reference.attachment.clone();
        self.media.transcripts.insert(key.clone(), Translation::Loading);
        cx.notify();
        self.with_local(reference, cx, move |_, path, _, cx| {
            crate::rt::spawn_for(
                cx.weak_entity(),
                async move { assistant.client.transcribe(&path).await },
                move |this, result, cx| {
                    let value = match result {
                        Ok(text) => Translation::Text(text),
                        Err(error) => Translation::Error(error.0),
                    };
                    this.media.transcripts.insert(key, value);
                    cx.notify();
                },
            );
        });
    }

    /// On macOS, Quick Look can zoom out of an attachment that is already here. Elsewhere
    /// keep the conversation's own preview, including its download, copy and save actions.
    pub fn show_attachment(&mut self, reference: &AttachmentRef, window: WindowId, cx: &mut Context<Self>) {
        #[cfg(target_os = "macos")]
        if message::uses_quick_look(cx.theme().preset) && Self::quick_look(reference, window, cx) {
            return;
        }
        let viewer = self.viewer.get_or_insert_with(|| cx.new(crate::viewer::Viewer::new)).clone();
        let (thread, guid) = (cx.weak_entity(), reference.attachment.clone());
        cx.defer(move |cx| {
            if let Some(thread) = thread.upgrade() {
                viewer.update(cx, |viewer, cx| viewer.show(&thread, &guid, window, cx));
            }
        });
    }

    #[cfg(target_os = "macos")]
    fn quick_look(reference: &AttachmentRef, window: WindowId, cx: &mut Context<Self>) -> bool {
        let Some(store) = bridge::store(cx) else { return false };
        let items: Vec<(String, nd::system::PreviewItem)> = {
            let state = store.state();
            let Some(chat) = state.selected_chat.clone() else { return false };
            conversation_messages(&state, &chat)
                .iter()
                .flat_map(|m| m.attachments.iter())
                .filter(|a| !a.hidden)
                .filter_map(|a| {
                    let path = a.local_path.clone()?;
                    let source = if a.mime.starts_with("image/") {
                        format!("img-{}", a.guid)
                    } else {
                        format!("att-{}", a.guid)
                    };
                    Some((a.guid.clone(), nd::system::PreviewItem { path, source: Some(source.into()) }))
                })
                .collect()
        };
        let Some(index) = items.iter().position(|(guid, _)| *guid == reference.attachment) else { return false };
        let items = items.into_iter().map(|(_, item)| item).collect();
        nd::system::quick_look(window, items, index, cx)
    }

    /// Waits for a download, the store's own included, so that its failure is told here.
    pub fn join_download(&mut self, reference: &AttachmentRef, cx: &mut Context<Self>) {
        if !self.media.fetching.contains(&reference.attachment) {
            self.download(reference, cx);
        }
    }

    /// Notifies with the progress of this attachment's download, and of no other.
    pub fn follow_download(&mut self, guid: Option<&str>, cx: &mut Context<Self>) {
        let wanted = guid.map(|guid| Topic::Download(guid.to_owned()));
        let id = cx.entity_id();
        self.watched.retain(|topic| {
            let keep = !matches!(topic, Topic::Download(_)) || Some(topic) == wanted.as_ref();
            if !keep {
                Bridge::unwatch(cx, topic, id);
            }
            keep
        });
        if let Some(topic) = wanted {
            self.watch(topic, cx);
        }
    }

    /// Steps the typing dots while the bubble shows, and stops when it goes.
    fn typing_tick(&mut self, typing: bool, cx: &mut Context<Self>) {
        if !typing || self.typing_timer {
            return;
        }
        self.typing_timer = true;
        let weak = cx.weak_entity();
        crate::rt::after(TYPING_STEP, move |cx| {
            weak.update(cx, |this, cx| {
                this.typing_timer = false;
                if this.slots.borrow().contains_key("typing") {
                    this.lit = (this.lit + 1) % 3;
                    this.list.invalidate(&"typing".to_owned(), cx);
                    this.typing_tick(true, cx);
                }
            });
        });
    }

    fn scroll_to(&mut self, guid: &str, cx: &mut Context<Self>) -> bool {
        let key = self.slots.borrow().iter().find_map(|(key, slot)| match slot {
            Slot::Message { data, .. } if data.message.guid == guid => Some(key.clone()),
            _ => None,
        });
        let Some(key) = key else { return false };
        self.list.scroll_to(key, Align::Start, px(JUMP_OFFSET), cx);
        self.highlight = Some(guid.to_owned());
        let target = guid.to_owned();
        let weak = cx.weak_entity();
        crate::rt::after(HIGHLIGHT_FOR, move |cx| {
            weak.update(cx, |this, cx| {
                if this.highlight.as_deref() == Some(target.as_str()) {
                    this.highlight = None;
                    cx.notify();
                }
            });
        });
        cx.notify();
        true
    }

    /// Scrolls to a quoted message, paging older history (up to twelve pages) until it is in
    /// memory.
    pub fn jump_to(&mut self, guid: &str, cx: &mut Context<Self>) {
        if self.thread_for.take().is_some() {
            cx.notify();
        }
        if self.scroll_to(guid, cx) {
            return;
        }
        let (Some(store), Some(primary)) = (bridge::store(cx), self.primary.clone()) else { return };
        self.pending_jump = Some(guid.to_owned());
        let target = guid.to_owned();
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move {
                for _ in 0..JUMP_PAGES {
                    let (found, older) = {
                        let state = store.state();
                        (state.find_message(&primary, &target).is_some(), conversation_has_older(&state, &primary))
                    };
                    if found || !older {
                        break;
                    }
                    store.load_earlier(&primary).await;
                }
            },
            |_, (), cx| cx.notify(),
        );
    }

    pub fn open_reply_thread(&mut self, guid: &str, cx: &mut Context<Self>) {
        self.thread_for = Some(guid.to_owned());
        cx.notify();
    }

    pub fn close_reply_thread(&mut self, cx: &mut Context<Self>) {
        self.thread_for = None;
        cx.notify();
    }

    pub fn toggle_translation(&mut self, guid: &str, cx: &mut Context<Self>) {
        cx.notify();
        if self.translations.remove(guid).is_some() {
            return;
        }
        let Some(assistant) = self.assistant.clone() else { return };
        let Some(text) = bridge::store(cx).and_then(|store| {
            let state = store.state();
            self.primary.as_deref().and_then(|p| {
                conversation_messages(&state, p).into_iter().find(|m| m.guid == guid).map(|m| m.text.clone())
            })
        }) else {
            return;
        };
        self.translations.insert(guid.to_owned(), Translation::Loading);
        let key = guid.to_owned();
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move { assistant.client.translate(&text, &assistant.language).await },
            move |this, result, cx| {
                if let Some(slot) = this.translations.get_mut(&key) {
                    *slot = match result {
                        Ok(text) => Translation::Text(text),
                        Err(error) => Translation::Error(error.0),
                    };
                    cx.notify();
                }
            },
        );
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        if self.requested_older || self.empty || self.thread_for.is_some() {
            return;
        }
        let (Some(store), Some(primary)) = (bridge::store(cx), self.primary.clone()) else { return };
        {
            let state = store.state();
            if !conversation_has_older(&state, &primary) || conversation_loading(&state, &primary) {
                return;
            }
        }
        self.requested_older = true;
        crate::rt::spawn_for(cx.weak_entity(), async move { store.load_earlier(&primary).await }, |this, (), cx| {
            this.requested_older = false;
            cx.notify();
        });
    }

    fn row(&mut self, key: String, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let slot = self.slots.borrow().get(&key).cloned();
        match slot {
            None => div().into_any_element(),
            Some(Slot::Caption { text, strong }) => message::caption_row(&key, &text, strong, &theme),
            Some(Slot::Typing) => message::typing_row(self.lit, self.typing_who.as_ref(), self.is_group, &theme),
            Some(Slot::Message { data, props }) => {
                if data.message.attachment_pending {
                    self.media.compact_attachments.insert(key.clone());
                }
                let entering = match self.entering.get_mut(&key) {
                    Some(first) => {
                        let now = window.now();
                        let started = *first.get_or_insert(now);
                        let fresh = now - started < ENTER_WINDOW;
                        if !fresh {
                            self.entering.remove(&key);
                        }
                        fresh
                    }
                    None => false,
                };
                let hover_key = key.clone();
                let content = message::render(&data, &props, &self.media, &theme);
                div()
                    .w_full()
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| this.hover_row(&hover_key, *hovered, cx)))
                    .when(entering, |row| row.animate(Animation::ease_out(ENTER)).enter_from(|pose| pose.opacity(0.)))
                    .child(content)
                    .into_any_element()
            }
        }
    }

    fn hover_row(&mut self, key: &str, hovered: bool, cx: &mut Context<Self>) {
        let next = if hovered {
            Some(key.to_owned())
        } else if self.hovered.as_deref() == Some(key) {
            None
        } else {
            return;
        };
        if next != self.hovered {
            self.hovered = next;
            cx.notify();
        }
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let label = if self.chat.as_ref().is_some_and(|chat| chat.service != Service::IMessage) {
            "Text Message"
        } else {
            "iMessage"
        };
        let theme = cx.theme().clone();
        v_flex()
            .id("thread-empty")
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .children(self.chat.as_ref().map(|chat| ui::chat_avatar(chat, 64.)))
            .child(label_text(label, &theme))
            .child(text("Send the first message below.").text_color(theme.text.secondary))
            .into_any_element()
    }
}

fn label_text(value: &'static str, theme: &Theme) -> Text {
    text(value).font_weight(FontWeight::SEMIBOLD).text_size(theme.type_scale.headline).text_color(theme.text.primary)
}

fn mime_guess(path: &std::path::Path) -> String {
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        _ => "application/octet-stream",
    }
    .to_owned()
}

struct PropsInput {
    primary: String,
    is_group: bool,
    capabilities: messages_core::Capabilities,
    assistant: bool,
    width: Option<f32>,
}

/// The rows of a reply thread: the root message, then every reply, each standing alone.
fn reply_rows(messages: &[Arc<Message>], root: &str, is_group: bool) -> Vec<Row> {
    let mut subset: Vec<Arc<Message>> = messages.iter().filter(|m| m.guid == root).cloned().collect();
    subset.extend(messages.iter().filter(|m| m.reply_to.as_deref() == Some(root)).cloned());
    let options =
        BuildOptions { is_group, typing: false, loading: false, online: true, silenced_by: None, now: ui::now_ms() };
    build_rows(&subset, &options)
        .into_iter()
        .filter_map(|row| match row {
            Row::Message(mut data) => {
                data.position = RunPosition::Single;
                data.show_sender = is_group && !data.message.from_me;
                data.receipt = None;
                data.notify = false;
                data.show_quote = false;
                Some(Row::Message(data))
            }
            Row::Separator { .. } => Some(row),
            _ => None,
        })
        .collect()
}

/// Swiping a message right replies to it, as in Messages.
fn reply_action(slots: &HashMap<String, Slot>, key: &str) -> RowActions {
    match slots.get(key) {
        Some(Slot::Message { data, props }) if message::can_reply(&data.message, &props.capabilities) => {
            let reply = row_action("Reply").icon("reply").dispatch(Reply(message::at(data)));
            RowActions::new().swipe_to_act(px(REPLY_AT)).leading(reply)
        }
        _ => RowActions::new(),
    }
}

/// What a row's output depends on, hashed: the list re-renders a row only when it moves.
fn version(slot: &Slot, media: &Media) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    match slot {
        Slot::Caption { text, strong } => (0u8, text, strong).hash(&mut h),
        Slot::Typing => 1u8.hash(&mut h),
        Slot::Message { data, props } => {
            2u8.hash(&mut h);
            (Arc::as_ptr(&data.message) as usize).hash(&mut h);
            (format!("{:?}", data.position), data.show_sender, data.notify, data.show_quote).hash(&mut h);
            data.receipt.as_ref().map(|r| (&r.text, r.failed)).hash(&mut h);
            (&props.quote, &props.replies, props.highlighted, &props.translation, props.assistant).hash(&mut h);
            (props.hovered, message::sized_by_width(&data.message).then_some(props.max_width)).hash(&mut h);
            format!("{:?}", props.capabilities).hash(&mut h);
            for attachment in &data.message.attachments {
                let guid = &attachment.guid;
                (
                    media.fetching.contains(guid),
                    media.failed.contains(guid),
                    media.errors.get(guid),
                    media.posters.get(guid),
                    media.playing.as_ref() == Some(guid),
                    media.unplayable.contains(guid),
                    media.transcripts.get(guid),
                )
                    .hash(&mut h);
            }
        }
    }
    h.finish()
}

impl Render for Thread {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        message::close_stale_menu(window.id(), cx);
        if !self.assistant_loaded && bridge::config(cx).is_some() {
            self.load_assistant(cx);
        }
        self.refresh(cx);
        let jump = cx.try_global::<PendingJump>().and_then(|j| j.0.borrow().clone());
        if let Some((chat, message)) = jump
            && self.primary.as_deref() == Some(chat.as_str())
        {
            cx.global::<PendingJump>().0.replace(None);
            self.jump_to(&message, cx);
        }

        let header = self.thread_for.as_ref().map(|root| {
            let replies = self
                .slots
                .borrow()
                .values()
                .filter(|s| matches!(s, Slot::Message { data, .. } if data.message.guid != *root))
                .count();
            h_flex()
                .id("reply-thread-header")
                .gap_2()
                .h(px(40.))
                .px_3()
                .flex_none()
                .child(
                    button("thread-back", "Back")
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close_reply_thread(cx))),
                )
                .child(label("Thread").text_style(TextStyle::Headline))
                .child(
                    label(if replies == 1 { "1 reply".to_owned() } else { format!("{replies} replies") }).secondary(),
                )
        });
        let body = if self.primary.is_none() {
            div().into_any_element()
        } else if self.empty && self.thread_for.is_none() {
            self.render_empty(cx)
        } else if self.loading_empty {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(label("Loading earlier messages\u{2026}").secondary())
                .into_any_element()
        } else {
            let slots = self.slots.clone();
            list("thread", &self.list, cx.processor(Self::row))
                .estimated_row_height(px(44.))
                .row_actions(move |key: String, _| reply_action(&slots.borrow(), &key))
                .on_near_start({
                    let weak = cx.weak_entity();
                    move |_, cx| {
                        weak.update(cx, |this, cx| this.load_older(cx));
                    }
                })
                .size_full()
                .into_any_element()
        };
        v_flex()
            .id("thread-view")
            .on_resize({
                let thread = cx.weak_entity();
                move |size, _, cx| {
                    let adwaita = ui::look(cx) == ui::Look::Adwaita;
                    thread.update(cx, |this, cx| {
                        if size.width > 0. {
                            let before = this.width.replace(size.width);
                            if adwaita && message::media_resized(before, size.width) {
                                cx.notify();
                            }
                        }
                    });
                }
            })
            .size_full()
            .children(header)
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use messages_core::StoreOptions;
    use messages_core::demo::DemoTransport;
    use nd::system::fake::Call;
    use nd::test::TestApp;

    use super::*;

    const ALEX: &str = "iMessage;-;+14155550134";

    struct Blank;

    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[test]
    fn a_voice_note_plays_alone_and_says_when_it_cannot() {
        let mut app = TestApp::new();
        let (system, fake) = System::fake();
        let thread = app.new(Thread::new);
        let at = |guid: &str| PathBuf::from(format!("/tmp/{guid}.m4a"));
        let states = || fake.state().players.values().map(|player| player.state).collect::<Vec<_>>();
        thread.update(&mut app, |thread, cx| {
            thread.system = system;
            thread.play_audio("one".into(), at("one"), cx);
            let first = thread.player.as_ref().unwrap().id();
            assert_eq!(thread.media.playing.as_deref(), Some("one"));

            thread.play_audio("two".into(), at("two"), cx);
            assert_eq!(states(), [AudioState::Playing], "the first one stopped");
            thread.audio_over(first, true, cx);
            assert_eq!(thread.media.playing.as_deref(), Some("two"), "the first one's end is not the second's");

            let second = thread.player.as_ref().unwrap().id();
            thread.audio_over(second, false, cx);
            assert!(thread.media.playing.is_none() && thread.media.errors.is_empty());

            thread.play_audio("three".into(), at("three"), cx);
            let third = thread.player.as_ref().unwrap().id();
            thread.audio_over(third, true, cx);
            assert!(thread.media.playing.is_none());
            assert!(thread.media.unplayable.contains("three"));
        });
    }

    #[test]
    fn a_document_shows_in_the_preview_window_and_opens_only_from_there() {
        const NADIA: &str = "iMessage;-;+34612345678";
        let mut app = TestApp::new();
        app.set_reduce_motion(true);
        let (system, fake) = System::fake();
        let options = StoreOptions { reconcile_every_ms: Some(0), warm_chats: Some(0), ..StoreOptions::default() };
        let store = MessagesStore::new(Arc::new(DemoTransport::new()), options, crate::rt::handle());
        crate::rt::handle().block_on(store.start());
        crate::rt::handle().block_on(store.select_chat(Some(NADIA)));
        let references: Vec<AttachmentRef> = conversation_messages(&store.state(), NADIA)
            .iter()
            .flat_map(|m| m.attachments.iter().map(move |a| (m, a)))
            .filter(|(m, a)| message::kind_of(m, a) == Kind::File)
            .map(|(m, a)| AttachmentRef {
                at: MessageRef { chat: m.chat_guid.clone(), message: m.guid.clone() },
                attachment: a.guid.clone(),
            })
            .collect();
        assert!(!references.is_empty(), "the demo has a document");
        bridge::set_store(&mut app, store);
        let thread = app.new(Thread::new);
        let size = nd::test::Size { width: 800., height: 600. };
        let window = app.open_window(size, |_, cx| cx.new(|_| Blank)).id();
        let opened = || fake.calls().iter().filter(|call| matches!(call, Call::OpenPath(_) | Call::OpenUrl(_))).count();
        thread.update(&mut app, |thread, _| thread.system = system);
        for reference in references {
            thread.update(&mut app, |thread, cx| thread.show_attachment(&reference, window, cx));
            app.run_until_idle();
            let viewer = thread.read(&app).viewer.clone().expect("the preview");
            assert_eq!(viewer.read(&app).showing(&app).as_deref(), Some(reference.attachment.as_str()));
            assert_eq!(opened(), 0);
        }
    }

    #[test]
    fn a_refused_voice_note_opens_elsewhere_only_when_asked() {
        let mut app = TestApp::new();
        let (system, fake) = System::fake();
        let thread = app.new(Thread::new);
        let options = StoreOptions { reconcile_every_ms: Some(0), warm_chats: Some(0), ..StoreOptions::default() };
        let store = MessagesStore::new(Arc::new(DemoTransport::new()), options, crate::rt::handle());
        crate::rt::handle().block_on(store.start());
        crate::rt::handle().block_on(store.select_chat(Some(ALEX)));
        let reference = {
            let state = store.state();
            let messages = conversation_messages(&state, ALEX);
            let is_file = |a: &messages_core::Attachment| {
                a.local_path.as_ref().is_some_and(|path| !path.to_string_lossy().starts_with("data:"))
            };
            let picture = messages.iter().find_map(|m| Some((m, m.attachments.iter().find(|a| is_file(a))?)));
            let (message, attachment) = picture.expect("a file that is here");
            AttachmentRef {
                at: MessageRef { chat: message.chat_guid.clone(), message: message.guid.clone() },
                attachment: attachment.guid.clone(),
            }
        };
        bridge::set_store(&mut app, store);
        let guid = reference.attachment.clone();
        let opened = || fake.calls().iter().filter(|call| matches!(call, Call::OpenPath(_) | Call::OpenUrl(_))).count();
        thread.update(&mut app, |thread, cx| {
            thread.system = system;
            thread.toggle_audio(&reference, cx);
            assert_eq!(thread.media.playing.as_ref(), Some(&guid));
            let player = thread.player.as_ref().unwrap().id();
            thread.audio_over(player, true, cx);
            assert!(thread.media.unplayable.contains(&guid));
            assert_eq!(opened(), 0, "nothing starts on it unasked");
            thread.open_attachment(&reference, cx, |_, _| {});
            assert_eq!(opened(), 1);
            assert!(thread.media.unplayable.contains(&guid), "it still cannot play here");
            thread.toggle_audio(&reference, cx);
            assert!(thread.media.unplayable.is_empty(), "another try takes the button away");
        });
    }

    #[test]
    fn posters_come_a_few_at_a_time_and_only_for_videos_on_screen() {
        let mut app = TestApp::new();
        let thread = app.new(Thread::new);
        let videos: Vec<(String, PathBuf)> =
            (0..5).map(|n| (format!("v{n}"), PathBuf::from(format!("/nowhere/{n}.mp4")))).collect();
        let under_way = |thread: &Thread| {
            let mut guids: Vec<String> = thread.poster_tasks.keys().cloned().collect();
            guids.sort();
            guids
        };
        thread.update(&mut app, |thread, cx| {
            thread.fetch_posters(&videos, cx);
            assert_eq!(under_way(thread), ["v0", "v1", "v2"]);
            assert_eq!(thread.media.posters["v4"], Poster::Wanted, "the others wait");

            thread.poster_over("v0", Poster::Here("/nowhere/v0.jpg".into()), cx);
            thread.poster_over("v1", Poster::Missing { may_pass: false }, cx);
            thread.poster_over("v2", Poster::Missing { may_pass: true }, cx);
            thread.fetch_posters(&videos, cx);
            assert_eq!(under_way(thread), ["v3", "v4"], "what ended is not asked for again");

            thread.fetch_posters(&videos[3..4], cx);
            assert_eq!(under_way(thread), ["v3"], "v4 scrolled away");
            assert!(!thread.media.posters.contains_key("v4") && !thread.media.posters.contains_key("v2"));
            thread.take_poster("v4".into(), videos[4].1.clone(), cx);
            assert_eq!(under_way(thread), ["v3"], "and its file is not read any more");

            thread.fetch_posters(&videos[..3], cx);
            assert_eq!(under_way(thread), ["v2"], "one that may do better is asked for once it is back");
            assert!(thread.media.poster("v0").is_some() && thread.media.poster("v1").is_none());
        });
    }

    #[test]
    fn a_new_width_versions_only_the_rows_it_resizes() {
        let row = |text: &str, max_width: u32| {
            let message = Arc::new(Message { text: text.into(), ..Message::default() });
            move |wider: u32| {
                let data = MessageRowData {
                    key: "row".into(),
                    message: message.clone(),
                    position: RunPosition::Single,
                    show_sender: false,
                    receipt: None,
                    notify: false,
                    show_quote: false,
                };
                let props = RowProps {
                    primary: "chat".into(),
                    is_group: false,
                    max_width: max_width + wider,
                    capabilities: messages_core::Capabilities::default(),
                    assistant: false,
                    quote: None,
                    replies: None,
                    highlighted: false,
                    translation: None,
                    hovered: false,
                };
                version(&Slot::Message { data, props: Box::new(props) }, &Media::default())
            }
        };
        let (text, link) = (row("just text", 300), row("look https://example.com/a", 300));
        assert_eq!(text(0), text(40));
        assert_eq!(link(0), link(0));
        assert_ne!(link(0), link(40));
    }
}
