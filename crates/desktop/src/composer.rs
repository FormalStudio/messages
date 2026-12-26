//! The message field under the thread: nd's `composer` (the platform's text view, growing to
//! eight lines, Return sends, pasted and dropped files stage), with the reply and edit banners,
//! the scheduled sends, and the GIF, effect and send-later popovers around it. A keystroke only
//! calls `set_draft`, which wakes nothing but the draft's own watchers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use messages_core::clipboard::{Pasted, Written};
use messages_core::conversations::{conversation_guid, conversation_messages};
use messages_core::format::{format_scheduled_for, parse_schedule_time};
use messages_core::gifs::{Gif, KlipyClient, download_gif, favorite_gifs};
use messages_core::store::Session;
use messages_core::{Message, MessagesStore, Service};
use nd::components::media::{ATTACHMENT_THUMB, COMPOSER_ROW};
use nd::prelude::*;

use crate::actions::*;
use crate::bridge::{self, Bridge, Topic};
use crate::new_chat::Recipient;
use crate::ui;

const GIF_CELL: f32 = 84.;
const GIF_DEBOUNCE: Duration = Duration::from_millis(300);

/// The iOS expressive-send effects: bundle id, then label.
const EFFECTS: [(&str, &str); 13] = [
    ("impact", "Slam"),
    ("loud", "Loud"),
    ("gentle", "Gentle"),
    ("invisible", "Invisible Ink"),
    ("echo", "Echo"),
    ("spotlight", "Spotlight"),
    ("balloons", "Balloons"),
    ("confetti", "Confetti"),
    ("love", "Love"),
    ("lasers", "Lasers"),
    ("fireworks", "Fireworks"),
    ("shootingstar", "Shooting Star"),
    ("celebration", "Celebration"),
];

actions!(composer, [EditLast, PasteAttachments, ChooseFiles, ShowGifs, ShowEffects, ShowSendLater, AttachByPath]);

pub const CONTEXT: &str = "Composer";

/// Stands for the conversation that a new message has yet to start. The store keeps no draft of it.
const NEW_CHAT: &str = "new";

/// How many attachments one message takes.
const MAX_FILES: usize = 100;
/// Three rows of attachments, and enough of the fourth to see that there is one.
const FILES_HEIGHT: f32 = 144.;
/// The line under the files of New Message, and the buttons that take its place in the conversation.
pub const UNDER_FILES: f32 = 34.;
/// More attachments than this scroll, for the field to stay where it is.
const FEW_FILES: usize = 8;
const HANDED: &str = "composer.handed";

/// A file of New Message, on its way to a conversation or back.
pub struct Carried {
    file: Attachment,
    /// What was written to disk for New Message goes with this, unless it is sent.
    written: Option<Written>,
}

/// The files that New Message had for `chat`. Only their own button sends them, and only in the
/// session that the conversation was started in: Return or a click on Send can have been meant
/// for New Message, however late it comes.
struct Handed {
    chat: String,
    to: Vec<Recipient>,
    session: Session,
    files: Vec<Carried>,
}

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", EditLast, Some(CONTEXT)),
        KeyBinding::new("secondary-shift-v", PasteAttachments, Some(CONTEXT)),
    ]);
}

#[derive(Clone, Copy, Default, PartialEq)]
enum Popover {
    #[default]
    None,
    Gif,
    Effects,
    Schedule,
    Path,
}

#[derive(Default)]
struct GifState {
    query: SharedString,
    epoch: u64,
    loading: bool,
    items: Vec<Gif>,
}

/// Says what of a batch was not attached.
fn left_out(folders: usize, over: usize) -> Option<String> {
    let count = |n: usize, one: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {one}s")),
    };
    let over = count(over, "file").map(|files| format!("{files} over the {MAX_FILES} that go in one message"));
    let parts: Vec<String> = count(folders, "folder").into_iter().chain(over).collect();
    (!parts.is_empty()).then(|| format!("Not attached: {}", parts.join(", ")))
}

/// How many more attachments `draft` takes. What still waits for the picker or the clipboard is
/// counted once it comes.
fn room(draft: &Draft) -> usize {
    MAX_FILES.saturating_sub(draft.attachments.iter().filter(|a| a.path.is_some() || a.bytes.is_some()).count())
}

/// Attachments of the field `field` in rows that scroll: a hundred of them leave it where it is.
pub fn files_area(field: &str, chips: Vec<AnyElement>) -> AnyElement {
    v_flex()
        .id(format!("{field}.files"))
        .max_h(px(FILES_HEIGHT))
        .overflow_y_scroll()
        .child(h_flex().flex_wrap().gap_2().children(chips))
        .into_any_element()
}

/// What a toast would say, in a line above the field.
pub fn problem_line(problem: SharedString) -> AnyElement {
    h_flex()
        .px_4()
        .pt_2()
        .gap_2()
        .items_center()
        .child(v_flex().flex_1().min_w_0().child(label(problem).id("problem").tone(LabelTone::Danger).wraps()))
        .child(
            icon_button("problem.dismiss", Icon::X)
                .tooltip("Dismiss")
                .on_click(|_: &ClickEvent, _, cx| crate::root::with_root(cx, |root, cx| root.clear_toast(cx))),
        )
        .into_any_element()
}

/// As nd draws an attachment of the field `field`.
pub fn file_chip(
    field: &str,
    file: Attachment,
    fixed: bool,
    remove: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let id = file.id;
    let thumb = match file.preview {
        Some(source) => image(source)
            .id(format!("{field}.thumb.{id}"))
            .alt(file.name.clone())
            .size(px(ATTACHMENT_THUMB))
            .flex_none()
            .rounded_md()
            .into_any_element(),
        None => label("\u{1f4ce}").text_style(TextStyle::Title3).flex_none().into_any_element(),
    };
    h_flex()
        .id(format!("{field}.chip.{id}"))
        .gap_1()
        .max_w(px(220.))
        .items_center()
        .child(thumb)
        .child(label(file.name.clone()).text_style(TextStyle::Caption1).tone(LabelTone::Secondary).min_w_0())
        .child(
            icon_button(format!("{field}.remove.{id}"), Icon::X)
                .disabled(fixed)
                .tooltip(format!("Remove {}", file.name))
                .on_click(remove),
        )
        .into_any_element()
}

pub struct Composer {
    chat: Option<String>,
    pub(crate) draft: Draft,
    /// What is attached in the conversations that are not open.
    staged: HashMap<String, Draft>,
    /// How many attachments were staged before they had a file, which numbers them across every
    /// draft.
    pasted: u64,
    /// Why a pasted image has no file, by its attachment's id. One without a file that is not in
    /// here is still being read or saved.
    unsaved: HashMap<SharedString, String>,
    /// Where pasted images and GIFs are kept.
    dir: PathBuf,
    /// The store's draft as this view last saw or wrote it; a different one is loaded.
    last_draft: String,
    effect: Option<&'static str>,
    popover: Popover,
    schedule_text: SharedString,
    schedule_error: Option<String>,
    /// "Attach by Path": what is typed, and why the last one did not attach.
    path_text: SharedString,
    path_error: Option<String>,
    clipboard_notice: bool,
    gif: GifState,
    klipy: Option<Arc<KlipyClient>>,
    /// The field takes focus once the conversation, reply or edit it is for changes.
    focus_for: Option<(String, Option<String>, Option<String>)>,
    /// What was written for the draft of a new message.
    written: Vec<Written>,
    handed: Vec<Handed>,
    problem: Option<SharedString>,
}

impl Composer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        for topic in [Topic::Selection, Topic::Scheduled, Topic::GifFavorites, Topic::Connection] {
            Bridge::watch(cx, topic, &weak);
        }
        Self {
            chat: None,
            draft: Draft::default(),
            staged: HashMap::new(),
            pasted: 0,
            unsaved: HashMap::new(),
            dir: messages_core::config::attachments_dir(),
            last_draft: String::new(),
            effect: None,
            popover: Popover::None,
            schedule_text: SharedString::default(),
            schedule_error: None,
            path_text: SharedString::default(),
            path_error: None,
            clipboard_notice: false,
            gif: GifState::default(),
            klipy: None,
            focus_for: None,
            written: Vec::new(),
            handed: Vec::new(),
            problem: None,
        }
    }

    /// Holds the draft of a new message, for whoever shows it.
    pub fn for_new_chat(cx: &mut Context<Self>) -> Self {
        let mut composer = Self::new(cx);
        composer.chat = Some(NEW_CHAT.to_owned());
        composer
    }

    /// Follows the selected conversation and loads drafts the store changed (a send clears
    /// one, starting an edit fills it).
    pub(crate) fn sync(&mut self, cx: &mut Context<Self>) {
        let Some(store) = bridge::store(cx) else { return };
        let (primary, draft) = {
            let state = store.state();
            let primary =
                state.selected_chat.as_deref().map(|guid| conversation_guid(&state.grouping, guid).to_owned());
            let draft = primary.as_deref().and_then(|guid| state.drafts.get(guid)).cloned().unwrap_or_default();
            (primary, draft)
        };
        if primary != self.chat {
            self.switch_draft(primary.clone(), |chat| conversation_guid(&store.state().grouping, chat).to_owned());
            self.effect = None;
            self.popover = Popover::None;
            if let Some(guid) = &primary {
                for topic in [Topic::Draft(guid.clone()), Topic::ComposerMode(guid.clone()), Topic::Chat(guid.clone())]
                {
                    {
                        let weak = cx.weak_entity();
                        Bridge::watch(cx, topic, &weak);
                    }
                }
            }
            self.last_draft = String::new();
        }
        if draft != self.last_draft {
            self.last_draft = draft.clone();
            self.draft.text = draft.into();
        }
        if self.klipy.is_none()
            && let Some(klipy) = bridge::config(cx).and_then(|c| c.klipy.clone())
        {
            self.klipy = Some(Arc::new(KlipyClient::new(klipy.api_key, reqwest::Client::new())));
        }
    }

    /// Attachments stay with the conversation they were attached in, whichever of its chats
    /// `conversation` says that goes by now.
    fn switch_draft(&mut self, to: Option<String>, conversation: impl Fn(&str) -> String) {
        let mut left = std::mem::take(&mut self.draft);
        left.text = SharedString::default();
        if let Some(chat) = std::mem::replace(&mut self.chat, to).filter(|_| !left.attachments.is_empty()) {
            self.staged.insert(chat, left);
        }
        self.draft = self.chat.clone().and_then(|chat| self.take_staged(&chat, conversation)).unwrap_or_default();
    }

    fn take_staged(&mut self, chat: &str, conversation: impl Fn(&str) -> String) -> Option<Draft> {
        let key = self.staged.keys().find(|key| conversation(key) == chat).cloned()?;
        self.staged.remove(&key)
    }

    fn event(&mut self, event: &ComposerEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ComposerEvent::Attach => {
                self.plus_menu(window, cx);
                return;
            }
            ComposerEvent::Send => {
                self.send(cx);
                return;
            }
            _ => {}
        }
        self.change(event, cx);
    }

    pub fn change(&mut self, event: &ComposerEvent, cx: &mut Context<Self>) {
        // GPUI's window reports every drop, those on the field too, and `notify::event` stages
        // them. AppKit reports what is dropped or pasted on the field to the field alone.
        if matches!(event, ComposerEvent::Files(_)) && !cfg!(target_os = "macos") {
            return;
        }
        if let ComposerEvent::Files(_) | ComposerEvent::Images(_) = event {
            if let Some(chat) = self.chat.clone() {
                self.attach(&chat, event.clone(), cx);
            }
            return;
        }
        self.draft.apply(event);
        self.drop_unused();
        if let ComposerEvent::Edited(text) = event
            && let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone().filter(|chat| chat != NEW_CHAT))
            && text.as_ref() != self.last_draft
        {
            self.last_draft = text.to_string();
            store.set_draft(&chat, text);
        }
        cx.notify();
    }

    /// Whether the server sends files. Says why when it does not.
    fn takes_files(&self, cx: &App) -> bool {
        let Some(store) = bridge::store(cx) else { return true };
        let refused = {
            let state = store.state();
            (!state.capabilities.send_files).then(|| state.off_message("Sending files"))
        };
        let takes = refused.is_none();
        refused.into_iter().for_each(|why| store.report(why));
        takes
    }

    /// Stages `paths` in the new message.
    pub fn stage_in_new_chat(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.stage_files_in(NEW_CHAT, paths, cx);
    }

    /// Stages `paths` in the draft of `chat`, where they were asked for, which need not be the
    /// open one any more.
    pub fn stage_files_in(&mut self, chat: &str, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.attach(chat, ComposerEvent::Files(paths), cx);
    }

    /// The one way for files and pictures into a draft. Says what was left out.
    fn attach(&mut self, chat: &str, mut event: ComposerEvent, cx: &mut Context<Self>) {
        let Some(store) = bridge::store(cx).filter(|_| self.takes_files(cx)) else { return };
        let Some(draft) = self.draft_of(chat, cx) else {
            store.report("Not attached: the conversation is gone".to_owned());
            return;
        };
        let room = room(draft);
        let (mut folders, mut over) = (0, 0);
        match &mut event {
            ComposerEvent::Files(paths) => {
                let all = paths.len();
                paths.retain(|path| !path.is_dir());
                folders = all - paths.len();
                over = paths.len().saturating_sub(room);
                paths.truncate(room);
            }
            ComposerEvent::Images(images) => {
                over = images.len().saturating_sub(room);
                images.truncate(room);
            }
            _ => {}
        }
        draft.apply(&event);
        self.save_pasted(cx);
        left_out(folders, over).into_iter().for_each(|why| store.report(why));
        cx.notify();
    }

    /// The files of a new message, for the conversation it started.
    pub fn take_files(&mut self) -> Vec<Carried> {
        let files = std::mem::take(&mut self.draft.attachments).into_iter();
        let mut written = std::mem::take(&mut self.written);
        files
            .map(|file| {
                let ours = written.iter().position(|written| file.path.as_deref() == Some(written.path()));
                Carried { file, written: ours.map(|at| written.swap_remove(at)) }
            })
            .collect()
    }

    /// Puts files that have no conversation in the new message.
    pub fn put_back(&mut self, files: Vec<Carried>, cx: &mut Context<Self>) {
        for Carried { file, written } in files {
            let id = self.next_id();
            self.draft.attachments.push(Attachment { id, ..file });
            self.written.extend(written);
        }
        cx.notify();
    }

    /// Shows what New Message had for `chat` there, in a row of its own, and gives back what it
    /// does not take. The field takes the focus, also when `chat` was open before.
    pub fn take_over(
        &mut self,
        chat: &str,
        to: Vec<Recipient>,
        session: Session,
        mut files: Vec<Carried>,
        cx: &mut Context<Self>,
    ) -> Vec<Carried> {
        let Some(store) = bridge::store(cx).filter(|store| store.is_in(&session)) else { return files };
        let state = store.state();
        let chat = conversation_guid(&state.grouping, chat).to_owned();
        if state.chat(&chat).is_none() {
            return files;
        }
        drop(state);
        let at = self.handed_in(&store, &chat).unwrap_or_else(|| {
            self.handed.push(Handed { chat: chat.clone(), to, session, files: Vec::new() });
            self.handed.len() - 1
        });
        let room = MAX_FILES.saturating_sub(self.handed[at].files.len());
        let left = files.split_off(room.min(files.len()));
        for Carried { file, written } in files {
            let id = self.next_id();
            self.handed[at].files.push(Carried { file: Attachment { id, ..file }, written });
        }
        if self.chat.as_ref() == Some(&chat) {
            self.focus_for = None;
        }
        cx.notify();
        left
    }

    /// The files whose session is over, with whom they are for, per conversation. Those of a
    /// conversation that was deleted go with it.
    pub fn stranded(&mut self, cx: &mut Context<Self>) -> Vec<(Vec<Recipient>, Vec<Carried>)> {
        let store = bridge::store(cx);
        let over = |handed: &mut Handed| !store.as_ref().is_some_and(|store| store.is_in(&handed.session));
        let stranded: Vec<_> = self.handed.extract_if(.., over).map(|handed| (handed.to, handed.files)).collect();
        let before = self.handed.len();
        if let Some(store) = &store {
            let state = store.state();
            self.handed.retain(|handed| state.chat(conversation_guid(&state.grouping, &handed.chat)).is_some());
        }
        if !stranded.is_empty() || self.handed.len() < before {
            cx.notify();
        }
        stranded
    }

    /// Whether the open conversation shows its row.
    pub fn shows_handed(&self, cx: &App) -> bool {
        bridge::store(cx).zip(self.chat.as_deref()).is_some_and(|(store, chat)| self.handed_in(&store, chat).is_some())
    }

    /// An error that is shown above the field: a toast would cover the files under it.
    pub fn set_problem(&mut self, problem: Option<SharedString>, cx: &mut Context<Self>) {
        if self.problem != problem {
            self.problem = problem;
            cx.notify();
        }
    }

    /// The row of `chat`, as long as its files may go there.
    fn handed_in(&self, store: &MessagesStore, chat: &str) -> Option<usize> {
        let state = store.state();
        let shown = |guid: &str| conversation_guid(&state.grouping, guid) == chat;
        self.handed.iter().position(|handed| store.is_in(&handed.session) && shown(&handed.chat))
    }

    fn send_handed(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone()) else { return };
        if !self.takes_files(cx) {
            return;
        }
        let Some(at) = self.handed_in(&store, &chat) else { return };
        let Handed { session, files, .. } = &mut self.handed[at];
        // One that does not go waits for `stranded`: the session ended with this click.
        for Carried { written, .. } in files.extract_if(.., |carried| {
            carried.file.path.as_ref().is_some_and(|path| store.send_attachment_in(session, &chat, path))
        }) {
            written.map(Written::keep);
        }
        self.handed.retain(|handed| !handed.files.is_empty());
        cx.notify();
    }

    /// `None` is all of them.
    fn discard_handed(&mut self, id: Option<&SharedString>, cx: &mut Context<Self>) {
        let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone()) else { return };
        let Some(at) = self.handed_in(&store, &chat) else { return };
        self.handed[at].files.retain(|carried| id.is_some_and(|id| &carried.file.id != id));
        self.handed.retain(|handed| !handed.files.is_empty());
        cx.notify();
    }

    fn handed_row(&self, store: &MessagesStore, chat: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let files = &self.handed[self.handed_in(store, chat)?].files;
        let chips = files.iter().map(|Carried { file, .. }| {
            let id = file.id.clone();
            let remove = cx.listener(move |this, _: &ClickEvent, _, cx| this.discard_handed(Some(&id), cx));
            file_chip(HANDED, file.clone(), false, remove)
        });
        let chips = files_area(HANDED, chips.collect());
        let (send, count) = match files.len() {
            1 => ("Send File", "1 file from New Message".to_owned()),
            count => ("Send Files", format!("{count} files from New Message")),
        };
        let actions = h_flex()
            .h(px(UNDER_FILES))
            .gap_2()
            .items_center()
            .child(
                button(format!("{HANDED}.send"), send)
                    .focusable()
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.send_handed(cx))),
            )
            .child(
                button(format!("{HANDED}.discard"), "Discard")
                    .focusable()
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.discard_handed(None, cx))),
            )
            .child(label(count).text_style(TextStyle::Caption1).secondary().min_w_0());
        Some(v_flex().id(HANDED).px_4().pb_2().gap_2().child(chips).child(actions).into_any_element())
    }

    /// The draft of `chat`, None when there is no such conversation any more.
    fn draft_of(&mut self, chat: &str, cx: &mut Context<Self>) -> Option<&mut Draft> {
        let store = bridge::store(cx)?;
        let conversation = |chat: &str| conversation_guid(&store.state().grouping, chat).to_owned();
        let chat = conversation(chat);
        if self.chat.as_deref().map(conversation).as_ref() == Some(&chat) {
            return Some(&mut self.draft);
        }
        store.state().chat(&chat)?;
        let draft = self.take_staged(&chat, conversation).unwrap_or_default();
        Some(self.staged.entry(chat).or_insert(draft))
    }

    fn next_id(&mut self) -> SharedString {
        self.pasted += 1;
        format!("pasted-{}", self.pasted).into()
    }

    /// Removes what was written for a new message and is not in it.
    fn drop_unused(&mut self) {
        let files = &self.draft.attachments;
        self.written.retain(|written| files.iter().any(|file| file.path.as_deref() == Some(written.path())));
    }

    /// `written` stays for as long as a new message has it. Elsewhere nothing removes it.
    fn hold(&mut self, written: Written) {
        if self.chat.as_deref() == Some(NEW_CHAT) {
            self.written.push(written);
            self.drop_unused();
        } else {
            written.keep();
        }
    }

    /// Holds the draft for files that were asked for and are not known yet.
    fn await_files(&mut self, cx: &mut Context<Self>) -> SharedString {
        let id = self.next_id();
        self.draft.attachments.push(Attachment {
            id: id.clone(),
            name: "Attachment".into(),
            preview: None,
            path: None,
            bytes: None,
        });
        cx.notify();
        id
    }

    /// Stages `paths` in place of what [`Self::await_files`] put in the draft of `chat`, unless
    /// that was removed meanwhile.
    fn files_arrived(&mut self, id: &SharedString, chat: &str, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let mut waiting = false;
        for draft in std::iter::once(&mut self.draft).chain(self.staged.values_mut()) {
            draft.attachments.retain(|attachment| {
                waiting |= &attachment.id == id;
                &attachment.id != id
            });
        }
        cx.notify();
        if waiting && !paths.is_empty() {
            self.stage_files_in(chat, paths, cx);
        }
    }

    pub(crate) fn send(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone()) else { return };
        let editing = store.state().editing.get(&chat).cloned();
        if editing.is_none() && !self.all_saved() {
            return;
        }
        let refused = {
            let state = store.state();
            (editing.is_none() && !state.capabilities.send_text).then(|| state.off_message("Sending messages"))
        };
        if let Some(why) = refused {
            store.report(why);
            return;
        }
        let Some(out) = self.draft.apply(&ComposerEvent::Send) else { return };
        if let Some(target) = editing {
            // An edit takes none, so they wait for the next message.
            self.draft.attachments = out.attachments;
            if let Some(text) = out.text {
                let edit = store.clone();
                crate::rt::detach(async move { edit.edit(&chat, &target, &text).await });
            }
            store.set_editing(&self.chat.clone().unwrap_or_default(), None);
        } else {
            deliver(&store, &chat, out, self.effect);
        }
        self.last_draft = String::new();
        self.effect = None;
        cx.notify();
    }

    /// Whether all of the draft is there, every attachment with its file; until then it does not go.
    pub fn all_saved(&self) -> bool {
        self.draft.attachments.iter().all(|attachment| attachment.path.is_some())
    }

    /// Writes what was just pasted to the attachment cache, where it is sent from. The drafts
    /// number their attachments each for themselves, so these get an id that finds them whichever
    /// draft is open by then.
    fn save_pasted(&mut self, cx: &mut Context<Self>) {
        let drafts = std::iter::once(&mut self.draft).chain(self.staged.values_mut());
        let pasted = drafts.flat_map(|draft| &mut draft.attachments);
        for attachment in pasted.filter(|a| a.path.is_none() && !a.id.starts_with("pasted-")) {
            let Some(bytes) = attachment.bytes.clone() else { continue };
            self.pasted += 1;
            let id = SharedString::from(format!("pasted-{}", self.pasted));
            attachment.id = id.clone();
            let (dir, stem) = (self.dir.clone(), format!("{id}-{}", ui::now_ms()));
            let end = format!("-{}", attachment.name);
            let saved = async move { Written::save(&dir, &stem, &end, &bytes).await };
            crate::rt::spawn_for(cx.weak_entity(), saved, move |this, saved, cx| {
                let drafts = std::iter::once(&mut this.draft).chain(this.staged.values_mut());
                let attachment = drafts.flat_map(|draft| &mut draft.attachments).find(|attachment| attachment.id == id);
                match (attachment, saved) {
                    (Some(attachment), Ok(written)) => {
                        attachment.path = Some(written.path().to_owned());
                        this.hold(written);
                    }
                    (Some(_), Err(error)) => {
                        this.unsaved.insert(id, format!("Could not be saved ({error})"));
                    }
                    (None, _) => {}
                }
                cx.notify();
            });
        }
    }

    /// Lets `area`, which holds the field, attach what is pasted in it.
    pub fn takes_pasted<E: InteractiveElement>(area: E, cx: &mut Context<Self>) -> E {
        area.key_context(CONTEXT).on_action(cx.listener(|this, _: &PasteAttachments, _, cx| this.paste_attachments(cx)))
    }

    /// What goes above the field `id`: the attachments that cannot go yet, and that the clipboard
    /// had none. nd shows the ones that can go, which are in the draft that is returned.
    fn above_field(&self, id: &str, cx: &mut Context<Self>) -> (Vec<AnyElement>, Draft) {
        let notice = self.nothing_pasted(cx);
        let chips = self.unsaved_chips(id, cx);
        let mut ready = self.draft.clone();
        ready.attachments.retain(|attachment| attachment.path.is_some());
        // nd shows Send for the ones it has, so it keeps one.
        let many = if ready.attachments.len() > FEW_FILES { ready.attachments.len() - 1 } else { 0 };
        let remove = |file: &Attachment| {
            let id = file.id.clone();
            cx.listener(move |this, _: &ClickEvent, _, cx| this.change(&ComposerEvent::Remove(id.clone()), cx))
        };
        let scrolling = ready.attachments.drain(..many).map(|file| {
            let remove = remove(&file);
            file_chip(id, file, false, remove)
        });
        let chips: Vec<AnyElement> = scrolling.chain(chips).collect();
        let area = (!chips.is_empty()).then(|| {
            let chips = if many > 0 {
                files_area(id, chips)
            } else {
                h_flex().flex_wrap().gap_2().children(chips).into_any_element()
            };
            div().px(px(11.)).pt(px(11.)).child(chips).into_any_element()
        });
        (notice.into_iter().chain(area).collect(), ready)
    }

    pub fn nothing_pasted(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        self.clipboard_notice.then(|| {
            text("Nothing to attach on the clipboard")
                .text_size(theme.type_scale.caption)
                .text_color(theme.text.tertiary)
                .px_4()
                .into_any_element()
        })
    }

    /// The attachments without a file yet, or that will not get one.
    pub fn unsaved_chips(&self, field: &str, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let unsaved = self.draft.attachments.iter().filter(|attachment| attachment.path.is_none());
        unsaved
            .map(|attachment| {
                let id = attachment.id.clone();
                let error = self.unsaved.get(&id).cloned();
                h_flex()
                    .id(format!("{field}.chip.{id}"))
                    .gap_1()
                    .items_center()
                    .child(match &error {
                        Some(_) => icon(Icon::File, 16.).text_color(theme.text.danger).into_any_element(),
                        None => spinner().into_any_element(),
                    })
                    .child(
                        text(attachment.name.clone())
                            .text_size(theme.type_scale.caption)
                            .text_color(theme.text.secondary),
                    )
                    .children(
                        error
                            .map(|error| text(error).text_size(theme.type_scale.caption).text_color(theme.text.danger)),
                    )
                    .child(
                        icon_button(format!("{field}.remove.{id}"), Icon::X)
                            .tooltip(format!("Remove {}", attachment.name))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.unsaved.remove(&id);
                                this.change(&ComposerEvent::Remove(id.clone()), cx);
                            })),
                    )
                    .into_any_element()
            })
            .collect()
    }

    /// Up on an empty draft edits my last message still inside the edit window.
    fn edit_last(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.draft.text.is_empty() {
            return false;
        }
        let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone()) else { return false };
        let target = {
            let state = store.state();
            if !state.capabilities.edit {
                return false;
            }
            let now = ui::now_ms();
            conversation_messages(&state, &chat)
                .into_iter()
                .rev()
                .find(|m| crate::rows::can_edit(m, now))
                .map(|m| m.guid.clone())
        };
        let Some(target) = target else { return false };
        store.set_editing(&chat, Some(&target));
        true
    }

    fn paste_attachments(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.clone().filter(|_| self.takes_files(cx)) else { return };
        let id = self.await_files(cx);
        let pasted = messages_core::clipboard::clipboard_attachments(self.dir.clone());
        crate::rt::spawn_for(cx.weak_entity(), pasted, move |this, pasted, cx| {
            let (pasted, written) = match pasted {
                Ok(Pasted { files, written }) => (Ok(files), written),
                Err(error) => (Err(error), None),
            };
            this.files_arrived(&id, &chat, pasted.as_ref().cloned().unwrap_or_default(), cx);
            written.into_iter().for_each(|written| this.hold(written));
            match pasted {
                Ok(paths) if paths.is_empty() => {
                    this.clipboard_notice = true;
                    let weak = cx.weak_entity();
                    crate::rt::after(Duration::from_millis(2500), move |cx| {
                        weak.update(cx, |this, cx| {
                            this.clipboard_notice = false;
                            cx.notify();
                        });
                    });
                }
                Ok(_) => {}
                Err(error) => {
                    if let Some(store) = bridge::store(cx) {
                        store.report(format!("Not attached: the image could not be saved ({error})"));
                    }
                }
            }
            cx.notify();
        });
    }

    fn schedule_at(&mut self, at: i64, cx: &mut Context<Self>) {
        let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone()) else { return };
        self.popover = Popover::None;
        cx.notify();
        if !self.can_schedule(&store) {
            return;
        }
        let text = self.draft.text.to_string();
        crate::rt::detach(async move { store.schedule_send(&chat, &text, at).await });
    }

    fn submit_schedule(&mut self, cx: &mut Context<Self>) {
        match parse_schedule_time(&self.schedule_text, ui::now_ms()) {
            Ok(at) => {
                self.schedule_error = None;
                self.schedule_text = SharedString::default();
                self.schedule_at(at, cx);
            }
            Err(error) => {
                self.schedule_error = Some(error);
                cx.notify();
            }
        }
    }

    fn set_gif_query(&mut self, query: SharedString, cx: &mut Context<Self>) {
        self.gif.query = query;
        self.gif.epoch += 1;
        let epoch = self.gif.epoch;
        let weak = cx.weak_entity();
        crate::rt::after(GIF_DEBOUNCE, move |cx| {
            weak.update(cx, |this, cx| {
                if this.gif.epoch == epoch {
                    this.search_gifs(cx);
                }
            });
        });
        cx.notify();
    }

    fn search_gifs(&mut self, cx: &mut Context<Self>) {
        let Some(klipy) = self.klipy.clone() else { return };
        self.gif.loading = true;
        let term = self.gif.query.trim().to_owned();
        let epoch = self.gif.epoch;
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move { if term.is_empty() { klipy.trending(1).await } else { klipy.search(&term, 1).await } },
            move |this, page, cx| {
                if this.gif.epoch == epoch {
                    this.gif.loading = false;
                    this.gif.items = page.map(|page| page.items).unwrap_or_default();
                    cx.notify();
                }
            },
        );
        cx.notify();
    }

    /// Closes the picker, downloads the full GIF and sends it. The picker is back as it was
    /// when that fails.
    fn pick_gif(&mut self, gif: Gif, cx: &mut Context<Self>) {
        self.popover = Popover::None;
        cx.notify();
        let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone()) else { return };
        let size = (gif.width > 0 && gif.height > 0)
            .then_some(messages_core::image::ImageSize { width: gif.width, height: gif.height });
        let dir = self.dir.clone();
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move { download_gif(&reqwest::Client::new(), &gif, &dir).await },
            move |this, path, cx| match path {
                Ok(path) => store.send_attachment(&chat, &path, size),
                Err(error) => {
                    store.report(format!("Not sent: the GIF could not be downloaded ({error})"));
                    if this.popover == Popover::None && this.chat.as_deref() == Some(&chat) {
                        this.popover = Popover::Gif;
                    }
                    cx.notify();
                }
            },
        );
    }

    fn banner(
        &self,
        id: &str,
        title: String,
        body: String,
        cx: &mut Context<Self>,
        clear: fn(&messages_core::MessagesStore, &str),
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let chat = self.chat.clone();
        h_flex()
            .id(id.to_owned())
            .gap_2()
            .px_3()
            .py_1()
            .mx_4()
            .mt_2()
            .rounded_lg()
            .bg(theme.surface.raised)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(text(title).font_weight(FontWeight::SEMIBOLD).text_size(theme.type_scale.caption))
                    .child(
                        text(ui::clamp_preview(&body, 80))
                            .text_size(theme.type_scale.caption)
                            .text_color(theme.text.secondary),
                    ),
            )
            .child(icon_button(format!("{id}-close"), Icon::X).tooltip("Cancel").on_click(move |_, _, cx| {
                if let (Some(store), Some(chat)) = (bridge::store(cx), chat.clone()) {
                    clear(&store, &chat);
                }
            }))
            .into_any_element()
    }

    fn gif_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        let favorites = bridge::store(cx).map(|store| favorite_gifs(&store.state().gif_favorites)).unwrap_or_default();
        let favorite_ids: std::collections::HashSet<String> = favorites.iter().map(|g| g.id.clone()).collect();
        let show_favorites = self.gif.query.trim().is_empty();
        let cell = |gif: &Gif, cx: &mut Context<Self>| {
            let pick = gif.clone();
            let fav = gif.clone();
            let favorited = favorite_ids.contains(&gif.id);
            div()
                .id(format!("gif-{}", gif.id))
                .w(px(GIF_CELL))
                .h(px(GIF_CELL))
                .rounded_md()
                .on_tap(cx.listener(move |this, _: &TapEvent, _, cx| this.pick_gif(pick.clone(), cx)))
                .child(image(ImageSource::url(gif.preview_url.clone())).contain().size_full().rounded_md())
                .child(div().absolute().top_1().right_1().child(
                    button(format!("gif-fav-{}", fav.id), if favorited { "\u{2665}" } else { "\u{2661}" }).on_click(
                        move |_, _, cx| {
                            if let Some(store) = bridge::store(cx) {
                                store.toggle_gif_favorite(&fav);
                            }
                        },
                    ),
                ))
        };
        let mut sections: Vec<AnyElement> = Vec::new();
        let grid = |label_text: &str, gifs: &[Gif], cx: &mut Context<Self>| {
            v_flex()
                .gap_1()
                .child(label(label_text.to_owned()).text_style(TextStyle::Caption1).secondary())
                .child(div().flex().flex_row().flex_wrap().gap_1().children(gifs.iter().map(|g| cell(g, cx))))
                .into_any_element()
        };
        if show_favorites && !favorites.is_empty() {
            sections.push(grid("Favorites", &favorites, cx));
        }
        if self.gif.loading && self.gif.items.is_empty() {
            sections.push(label("Loading\u{2026}").secondary().into_any_element());
        } else if self.gif.items.is_empty() && !show_favorites {
            sections
                .push(label(format!("No GIFs for \u{201c}{}\u{201d}", self.gif.query)).secondary().into_any_element());
        } else if !self.gif.items.is_empty() {
            let items = self.gif.items.clone();
            sections.push(grid(if show_favorites { "Trending" } else { "Results" }, &items, cx));
        }
        popover("gif-picker")
            .placement(Placement::Above)
            .w(px(300.))
            .h(px(340.))
            .p_2()
            .on_dismiss(cx.listener(|this, _: &Dismissed, _, cx| {
                this.popover = Popover::None;
                cx.notify();
            }))
            .child(
                v_flex()
                    .size_full()
                    .gap_2()
                    .child(
                        text_field("gif-search")
                            .search()
                            .text(self.gif.query.clone())
                            .placeholder("Search KLIPY")
                            .on_change(
                                cx.listener(|this, e: &TextChanged, _, cx| this.set_gif_query(e.text.clone(), cx)),
                            )
                            .on_submit(cx.listener(|this, _: &TextSubmitted, _, cx| {
                                this.gif.epoch += 1;
                                this.search_gifs(cx);
                            })),
                    )
                    .child(
                        v_flex().id("gif-results").flex_1().min_h_0().overflow_y_scroll().gap_2().children(sections),
                    ),
            )
            .into_any_element()
    }

    fn effects_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.effect;
        let mut col = v_flex().gap_0p5().child(
            button("effect-none", if current.is_none() { "\u{2713} No Effect" } else { "No Effect" }).on_click(
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.effect = None;
                    this.popover = Popover::None;
                    cx.notify();
                }),
            ),
        );
        for (id, title) in EFFECTS {
            let label_text = if current == Some(id) { format!("\u{2713} {title}") } else { title.to_owned() };
            col = col.child(button(format!("effect-{id}"), label_text).on_click(cx.listener(
                move |this, _: &ClickEvent, _, cx| {
                    this.effect = Some(id);
                    this.popover = Popover::None;
                    cx.notify();
                },
            )));
        }
        popover("effects")
            .placement(Placement::Above)
            .p_2()
            .on_dismiss(cx.listener(|this, _: &Dismissed, _, cx| {
                this.popover = Popover::None;
                cx.notify();
            }))
            .child(col)
            .into_any_element()
    }

    fn choose_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.clone().filter(|_| self.takes_files(cx)) else { return };
        let id = self.await_files(cx);
        let dialog = OpenDialog::file().multiple().title("Attach Files");
        let weak = cx.weak_entity();
        window.open_dialog(cx, dialog, move |paths, cx| {
            weak.update(cx, |this, cx| this.files_arrived(&id, &chat, paths.unwrap_or_default(), cx));
        });
    }

    /// The server schedules a text alone, so a draft with an attachment has no Send Later.
    fn can_schedule(&self, store: &messages_core::MessagesStore) -> bool {
        store.state().capabilities.scheduled_messages
            && !self.draft.text.trim().is_empty()
            && self.draft.attachments.is_empty()
    }

    /// What the "+" offers in the open conversation: GIFs, effects, send later.
    fn plus_offers(&self, cx: &App) -> (bool, bool, bool) {
        let Some(store) = bridge::store(cx) else { return (false, false, false) };
        let can_schedule = self.can_schedule(&store);
        let state = store.state();
        let sms = self.chat.as_deref().and_then(|c| state.chat(c)).is_some_and(|c| c.service != Service::IMessage);
        let editing = self.chat.as_ref().is_some_and(|c| state.editing.contains_key(c));
        (
            self.klipy.is_some() && state.capabilities.send_files,
            state.capabilities.effects && !sms && !editing,
            can_schedule,
        )
    }

    /// The "+": a menu over the button, one row per thing to add, each opening its panel beside the
    /// field. AppKit's menu on macOS as in Messages, the look's own elsewhere (WinUI's
    /// MenuFlyout, libadwaita's popover menu).
    fn plus_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (klipy, effects, can_schedule) = self.plus_offers(cx);
        let files = bridge::store(cx).is_none_or(|store| store.state().capabilities.send_files);
        if !files && !effects && !can_schedule {
            self.takes_files(cx);
            return;
        }
        let mut menu = ContextMenu::default().above().show_icons();
        if files {
            menu = menu.entry(MenuItem::action("Photos and Files\u{2026}", ChooseFiles).icon(Icon::Image));
        }
        if klipy {
            menu = menu.entry(MenuItem::action("GIFs", ShowGifs).icon(Icon::Smile));
        }
        if can_schedule {
            menu = menu.entry(MenuItem::action("Send Later", ShowSendLater).icon(Icon::Clock));
        }
        if effects {
            let label = if self.effect.is_some() { "Message Effects \u{2022}" } else { "Message Effects" };
            menu = menu.entry(MenuItem::action(label, ShowEffects).icon(Icon::Star));
        }
        if files {
            menu =
                menu.separator().entry(MenuItem::action("Attach by Path\u{2026}", AttachByPath).icon(Icon::FileText));
        }
        let window = window.id();
        if ui::look(cx) != ui::Look::Mac {
            // The drawn menu hangs off the button itself, above it.
            if let Some((plus, _)) = cx.node_with_id(window, "composer.attach") {
                cx.focus_id(window, "composer.field");
                nd::components::services::show_context_menu(cx, window, plus, 0., 0., menu);
            }
            return;
        }
        // The semantic tree is out of reach while this handler holds the window: the next turn.
        nd::system::spawn(async {}, move |(), cx| {
            let Some(tree) = cx.semantic_window(window) else { return };
            let find = |id: &str| tree.root.iter().find(|n| n.test_id.as_deref() == Some(id)).map(|n| (n.id, n.bounds));
            // AppKit draws the "+" inside the composer's own view, so the menu hangs off the
            // composer at the button's offset in it.
            let (Some((node, Some(composer))), Some((_, Some(plus)))) = (find("composer"), find("composer.attach"))
            else {
                return;
            };
            // The rows dispatch from the focused node, so the field takes focus first.
            if let Some((field, _)) = find("composer.field") {
                cx.focus(window, field);
            }
            let (x, y) = (plus.origin.x - composer.origin.x, plus.origin.y - composer.origin.y);
            nd::components::services::show_context_menu(cx, window, node, x, y, menu);
        });
    }

    fn open_panel(&mut self, to: Popover, cx: &mut Context<Self>) {
        self.popover = to;
        if to == Popover::Gif && self.gif.items.is_empty() {
            self.search_gifs(cx);
        }
        cx.notify();
    }

    /// Stages the typed path (`~` is the home folder) when it names a file.
    fn submit_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.path_text.trim().to_owned();
        if raw.is_empty() {
            return;
        }
        let path = match raw.strip_prefix('~') {
            Some(rest) => std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(rest.trim_start_matches('/')))
                .unwrap_or_else(|| PathBuf::from(&raw)),
            None => PathBuf::from(&raw),
        };
        if !path.is_file() {
            self.path_error = Some(format!("No file at {}", path.display()));
            cx.notify();
            return;
        }
        self.path_text = SharedString::default();
        self.path_error = None;
        self.popover = Popover::None;
        if let Some(chat) = self.chat.clone() {
            self.stage_files_in(&chat, vec![path], cx);
        }
    }

    fn path_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        popover("attach-path")
            .placement(Placement::Above)
            .w(px(360.))
            .p_3()
            .on_dismiss(cx.listener(|this, _: &Dismissed, _, cx| {
                this.popover = Popover::None;
                cx.notify();
            }))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        text_field("attach-path-field")
                            .text(self.path_text.clone())
                            .placeholder("Path to a file, for example ~/Pictures/photo.jpg")
                            .label("Path")
                            .on_change(cx.listener(|this, e: &TextChanged, _, cx| {
                                this.path_text = e.text.clone();
                                this.path_error = None;
                                cx.notify();
                            }))
                            .on_submit(cx.listener(|this, _: &TextSubmitted, _, cx| this.submit_path(cx))),
                    )
                    .children(self.path_error.clone().map(|e| text(e).text_color(theme.text.danger))),
            )
            .into_any_element()
    }

    fn schedule_popover(&self, cx: &mut Context<Self>) -> AnyElement {
        let now = ui::now_ms();
        let theme = cx.theme().clone();
        let mut options: Vec<(&str, i64)> = vec![("Send in 1 Hour", now + 3_600_000)];
        if let Ok(at) = parse_schedule_time("20:00", now).or_else(|_| parse_schedule_time("tomorrow 20:00", now)) {
            options.push(("Send Tonight at 20:00", at));
        }
        if let Ok(at) = parse_schedule_time("tomorrow 09:00", now) {
            options.push(("Send Tomorrow at 09:00", at));
        }
        popover("schedule")
            .placement(Placement::Above)
            .w(px(320.))
            .p_3()
            .on_dismiss(cx.listener(|this, _: &Dismissed, _, cx| {
                this.popover = Popover::None;
                cx.notify();
            }))
            .child(
                v_flex()
                    .gap_2()
                    .children(options.into_iter().map(|(title, at)| {
                        button(format!("schedule-{at}"), title)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.schedule_at(at, cx)))
                    }))
                    .child(
                        text_field("schedule-at")
                            .text(self.schedule_text.clone())
                            .placeholder("HH:MM, tomorrow HH:MM, or YYYY-MM-DD HH:MM")
                            .label("Send at")
                            .on_change(cx.listener(|this, e: &TextChanged, _, cx| {
                                this.schedule_text = e.text.clone();
                                cx.notify();
                            }))
                            .on_submit(cx.listener(|this, _: &TextSubmitted, _, cx| this.submit_schedule(cx))),
                    )
                    .children(self.schedule_error.clone().map(|e| text(e).text_color(theme.text.danger))),
            )
            .into_any_element()
    }
}

fn deliver(store: &messages_core::MessagesStore, chat: &str, out: Outgoing, effect: Option<&str>) {
    if let Some(text) = &out.text {
        store.send(chat, text, effect);
    }
    for path in out.attachments.into_iter().filter_map(|attachment| attachment.path) {
        store.send_attachment(chat, &path, None);
    }
}

/// The reply banner's line for a message.
fn replying_to(message: &Message) -> String {
    if message.from_me {
        "Replying to yourself".to_owned()
    } else {
        format!(
            "Replying to {}",
            message
                .sender
                .as_ref()
                .map(|h| messages_core::handle_name(h).to_owned())
                .unwrap_or_else(|| "message".into())
        )
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(cx);
        let Some(store) = bridge::store(cx) else { return div().into_any_element() };
        let Some(chat) = self.chat.clone() else { return div().into_any_element() };
        let (sms, replying, editing, scheduled) = {
            let state = store.state();
            let messages = conversation_messages(&state, &chat);
            let find = |guid: Option<&String>| guid.and_then(|g| messages.iter().find(|m| &m.guid == g).cloned());
            (
                state.chat(&chat).is_some_and(|c| c.service != Service::IMessage),
                find(state.replying_to.get(&chat)),
                find(state.editing.get(&chat)),
                state.scheduled.iter().filter(|s| s.chat_guid == chat).cloned().collect::<Vec<_>>(),
            )
        };
        let mode = (chat.clone(), replying.as_ref().map(|m| m.guid.clone()), editing.as_ref().map(|m| m.guid.clone()));
        let is_editing = editing.is_some();
        // Texts to an SMS or RCS conversation go out green, as their bubbles do.
        let sms_fill = sms.then(|| cx.theme().fill(nd::theme::FillRole::Success).0);
        // A new conversation, reply or edit puts the keyboard in the field, as in Messages. The
        // window applies the request once the field is mounted, at launch too.
        if self.focus_for.as_ref() != Some(&mode) {
            window.focus("composer.field");
            self.focus_for = Some(mode);
        }
        let theme = cx.theme().clone();
        let placeholder = if editing.is_some() {
            "Edit message"
        } else if sms {
            "Text Message"
        } else {
            "iMessage"
        };
        let now = ui::now_ms();

        let scheduled_rows = scheduled.into_iter().map(|item| {
            let id = item.id.clone();
            h_flex()
                .id(format!("scheduled-{}", item.id))
                .gap_2()
                .px_4()
                .py_1()
                .child(icon(Icon::Clock, 14.).text_color(theme.text.secondary))
                .child(
                    v_flex().flex_1().min_w_0().child(text(ui::clamp_preview(&item.text, 80))).child(
                        text(format!("Sends at {}", format_scheduled_for(item.send_at, now)))
                            .text_size(theme.type_scale.caption)
                            .text_color(theme.text.secondary),
                    ),
                )
                .child(button(format!("cancel-{}", item.id), "Cancel Send").on_click(move |_, _, cx| {
                    if let Some(store) = bridge::store(cx) {
                        let id = id.clone();
                        crate::rt::detach(async move { store.cancel_scheduled(&id).await });
                    }
                }))
        });

        let reply_banner = replying.map(|m| {
            let body = if m.text.is_empty() { "Attachment".to_owned() } else { m.text.clone() };
            self.banner("reply-banner", replying_to(&m), body, cx, |store, chat| store.set_replying_to(chat, None))
        });
        let edit_banner = editing.map(|m| {
            self.banner("edit-banner", "Editing".into(), m.text.clone(), cx, |store, chat| {
                store.set_editing(chat, None)
            })
        });

        let handed = self.handed_row(&store, &chat, cx);
        let (above, ready) = self.above_field("composer", cx);
        let held = !is_editing && !self.all_saved();

        if self.popover == Popover::Schedule && !self.can_schedule(&store) {
            self.popover = Popover::None;
        }
        // Messages' "+": everything that is not typing lives in one menu beside the field.
        let popover = match self.popover {
            Popover::None => None,
            Popover::Gif => Some(self.gif_popover(cx)),
            Popover::Effects => Some(self.effects_popover(cx)),
            Popover::Schedule => Some(self.schedule_popover(cx)),
            Popover::Path => Some(self.path_popover(cx)),
        };
        // The panels hang off a sliver beside the plus button: a popover needs an anchor with an
        // area to point at.
        let extras = div().id("composer-apps").w(px(1.)).h(px(COMPOSER_ROW)).children(popover);

        Self::takes_pasted(v_flex().id("composer-area"), cx)
            .w_full()
            .flex_none()
            .on_action(cx.listener(|this, _: &EditLast, _, cx| {
                if !this.edit_last(cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ChooseFiles, window, cx| this.choose_files(window, cx)))
            .on_action(cx.listener(|this, _: &ShowGifs, _, cx| this.open_panel(Popover::Gif, cx)))
            .on_action(cx.listener(|this, _: &ShowEffects, _, cx| this.open_panel(Popover::Effects, cx)))
            .on_action(cx.listener(|this, _: &ShowSendLater, _, cx| this.open_panel(Popover::Schedule, cx)))
            .on_action(cx.listener(|this, _: &AttachByPath, _, cx| this.open_panel(Popover::Path, cx)))
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| {
                let (Some(store), Some(chat)) = (bridge::store(cx), this.chat.clone()) else {
                    cx.propagate();
                    return;
                };
                let (replying, editing) = {
                    let state = store.state();
                    (state.replying_to.contains_key(&chat), state.editing.contains_key(&chat))
                };
                if !replying && !editing {
                    cx.propagate();
                    return;
                }
                store.set_replying_to(&chat, None);
                store.set_editing(&chat, None);
            }))
            .children(self.problem.clone().map(problem_line))
            .children(scheduled_rows)
            .children(reply_banner)
            .children(edit_banner)
            .children(above)
            .child(
                // Messages' bar, measured: the plus button 11 pt from the pane's edge and the
                // window's bottom (the menu's 1 pt anchor sits before it).
                h_flex().pl(px(10.)).pr(px(11.)).py(px(11.)).items_end().child(extras).child(
                    composer("composer", &ready)
                        .placeholder(placeholder)
                        .when(is_editing, |composer| {
                            composer.send_icon(Icon::symbolic("object-select-symbolic", Icon::CircleCheck), "Save Edit")
                        })
                        .when_some(sms_fill, |composer, fill| composer.send_fill(fill))
                        .when(held, |composer| composer.send_fill(theme.text.tertiary))
                        .flex_1()
                        .on_event(cx.listener(|this, e: &ComposerEvent, window, cx| this.event(e, window, cx))),
                ),
            )
            // Under the field, as the files in New Message, whose field grows upwards from there.
            .children(handed)
            .into_any_element()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::Path;
    use std::time::Instant;

    use messages_core::StoreOptions;
    use messages_core::demo::DemoTransport;
    use nd::components::forms::PastedImage;
    use nd::components::services::{AlertCallback, Chrome, ChromeServices, OpenCallback, SaveCallback};
    use nd::test::TestApp;
    use nd_ui::WindowId;

    const RUN: &str = "MESSAGES_TEST_COMPOSER_DIR";
    const FIRST: &str = "iMessage;-;+14155550134";

    /// Runs the test `name` again in a process of its own, with an empty directory: what comes
    /// back from tokio waits in one queue per process, which other tests fill too. `None` is
    /// the outer run, where the work is done by then.
    fn alone(name: &str) -> Option<PathBuf> {
        alone_in("composer", name)
    }

    impl Composer {
        /// The names of the files in the row of the open conversation.
        pub(crate) fn handed_names(&self, cx: &App) -> Vec<String> {
            let (Some(store), Some(chat)) = (bridge::store(cx), &self.chat) else { return Vec::new() };
            let files = self.handed_in(&store, chat).map(|at| self.handed[at].files.iter());
            files.into_iter().flatten().map(|carried| carried.file.name.to_string()).collect()
        }

        pub(crate) fn first_handed(&self) -> Option<SharedString> {
            self.handed.first().map(|handed| handed.files[0].file.id.clone())
        }

        pub(crate) fn click_send_handed(&mut self, cx: &mut Context<Self>) {
            self.send_handed(cx);
        }

        pub(crate) fn paste(&mut self, cx: &mut Context<Self>) {
            self.paste_attachments(cx);
        }
    }

    pub(crate) fn alone_in(module: &str, name: &str) -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os(RUN) {
            return Some(dir.into());
        }
        alone_by(std::process::Command::new(std::env::current_exe().unwrap()), module, name)
    }

    /// The same where no file gets larger than a few MiB, as on a disk that is full.
    #[cfg(unix)]
    pub(crate) fn alone_on_a_full_disk(module: &str, name: &str) -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os(RUN) {
            return Some(dir.into());
        }
        let mut limited = std::process::Command::new("/bin/sh");
        limited.args(["-c", r#"trap "" XFSZ; ulimit -f 4096; exec "$0" "$@""#]).arg(std::env::current_exe().unwrap());
        alone_by(limited, module, name)
    }

    fn alone_by(mut run: std::process::Command, module: &str, name: &str) -> Option<PathBuf> {
        let dir = std::env::temp_dir().join(format!("messages-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = run
            .args(["--exact", &format!("{module}::tests::{name}")])
            .env(RUN, &dir)
            .env("PATH", format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap_or_default()))
            .env("WAYLAND_DISPLAY", "none")
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .output()
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stdout));
        None
    }

    struct Fixture {
        app: TestApp,
        store: MessagesStore,
        composer: Entity<Composer>,
    }

    impl Fixture {
        /// The demo with its first chat open and pasted images going to `dir`.
        fn new(dir: &Path) -> Self {
            let mut app = TestApp::new();
            Bridge::install(&mut app);
            let options = StoreOptions { reconcile_every_ms: Some(0), warm_chats: Some(0), ..StoreOptions::default() };
            let store = MessagesStore::new(Arc::new(DemoTransport::new()), options, crate::rt::handle());
            crate::rt::handle().block_on(store.start());
            bridge::set_store(&mut app, store.clone());
            let composer = app.new(Composer::new);
            let mut fixture = Self { app, store, composer };
            fixture.with(|composer, _| composer.dir = dir.to_owned());
            fixture.open(FIRST);
            fixture
        }

        fn with<R>(&mut self, act: impl FnOnce(&mut Composer, &mut Context<Composer>) -> R) -> R {
            self.composer.clone().update(&mut self.app, act)
        }

        fn open(&mut self, chat: &str) {
            crate::rt::handle().block_on(self.store.select_chat(Some(chat)));
            self.with(|composer, cx| composer.sync(cx));
        }

        fn other(&self) -> String {
            let chats = messages_core::conversations::conversation_chats(&self.store.state());
            chats.iter().find(|chat| chat.guid != FIRST).unwrap().guid.clone()
        }

        fn write(&mut self, text: &str) {
            self.store.set_draft(FIRST, text);
            self.with(|composer, cx| {
                composer.sync(cx);
                let image = PastedImage { bytes: Arc::from(&b"pixels"[..]), mime: "image/png".into() };
                composer.change(&ComposerEvent::Images(vec![image.clone(), image]), cx);
            });
        }

        fn saved(&mut self) {
            self.until("the files", |fixture| fixture.with(|composer, _| composer.all_saved()));
        }

        fn draft(&mut self) -> (String, usize) {
            self.with(|composer, _| (composer.draft.text.to_string(), composer.draft.attachments.len()))
        }

        /// How many messages with `text`, and how many pasted images, `chat` has.
        fn sent(&self, chat: &str, text: &str) -> (usize, usize) {
            let state = self.store.state();
            let rows = state.messages.get(chat).map(|rows| rows.to_vec()).unwrap_or_default();
            let images =
                rows.iter().flat_map(|row| &row.attachments).filter(|file| file.name.ends_with("Pasted image.png"));
            (rows.iter().filter(|row| row.text == text).count(), images.count())
        }

        fn error(&self) -> String {
            self.store.state().error.clone().unwrap_or_default()
        }

        fn until(&mut self, what: &str, done: impl Fn(&mut Self) -> bool) {
            let start = Instant::now();
            while !done(self) {
                assert!(start.elapsed() < Duration::from_secs(20), "still waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
                nd::system::run_pending(&mut self.app);
            }
        }
    }

    #[test]
    fn a_draft_goes_only_once_every_file_in_it_is_saved() {
        let Some(dir) = alone("a_draft_goes_only_once_every_file_in_it_is_saved") else { return };
        let mut fixture = Fixture::new(&dir.join("images"));
        fixture.write("look at these");
        fixture.with(|composer, cx| composer.send(cx));
        fixture.write("look at these");
        fixture.with(|composer, cx| composer.send(cx));
        assert_eq!(fixture.draft(), ("look at these".to_owned(), 4));
        fixture.saved();
        assert_eq!(fixture.draft(), ("look at these".to_owned(), 4), "saving sends nothing by itself");
        assert_eq!(fixture.sent(FIRST, "look at these"), (0, 0));

        fixture.with(|composer, cx| composer.send(cx));
        assert_eq!(fixture.sent(FIRST, "look at these"), (1, 4), "the store has it at the click");
        assert_eq!(fixture.draft(), (String::new(), 0));
        assert_eq!(std::fs::read_dir(dir.join("images")).unwrap().count(), 4);
    }

    #[test]
    fn a_file_that_cannot_be_saved_holds_the_draft_until_it_is_removed() {
        let Some(dir) = alone("a_file_that_cannot_be_saved_holds_the_draft_until_it_is_removed") else { return };
        let in_the_way = dir.join("a file");
        std::fs::write(&in_the_way, b"").unwrap();
        let mut fixture = Fixture::new(&in_the_way);
        fixture.write("look at these");
        fixture.until("the errors", |fixture| fixture.with(|composer, _| composer.unsaved.len() == 2));
        fixture.with(|composer, cx| composer.send(cx));
        assert_eq!(fixture.draft(), ("look at these".to_owned(), 2));
        fixture.with(|composer, cx| {
            for attachment in composer.draft.attachments.clone() {
                composer.change(&ComposerEvent::Remove(attachment.id), cx);
            }
            composer.send(cx);
        });
        assert_eq!(fixture.sent(FIRST, "look at these"), (1, 0));
    }

    #[test]
    fn a_file_saved_after_another_conversation_was_opened_is_in_its_own_draft() {
        let Some(dir) = alone("a_file_saved_after_another_conversation_was_opened_is_in_its_own_draft") else { return };
        let mut fixture = Fixture::new(&dir);
        let other = fixture.other();
        fixture.write("for the first");
        fixture.open(&other);
        fixture.with(|composer, cx| {
            let image = PastedImage { bytes: Arc::from(&b"other"[..]), mime: "image/png".into() };
            composer.change(&ComposerEvent::Images(vec![image]), cx);
        });
        fixture.until("the files", |fixture| {
            fixture.with(|composer, _| {
                let mut drafts = std::iter::once(&composer.draft).chain(composer.staged.values());
                drafts.all(|draft| draft.attachments.iter().all(|attachment| attachment.path.is_some()))
            })
        });
        let read = |fixture: &mut Fixture| {
            let paths = fixture
                .with(|composer, _| composer.draft.attachments.iter().map(|a| a.path.clone()).collect::<Vec<_>>());
            paths.into_iter().map(|path| std::fs::read_to_string(path.unwrap()).unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(read(&mut fixture), ["other"]);
        fixture.open(FIRST);
        assert_eq!(read(&mut fixture), ["pixels", "pixels"]);
        fixture.with(|composer, cx| composer.send(cx));
        assert_eq!(fixture.sent(FIRST, "for the first"), (1, 2));
        assert_eq!(fixture.sent(&other, "for the first"), (0, 0));
    }

    /// `wl-paste` is a script of the test's own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_clipboard_image_that_cannot_be_saved_says_so_and_keeps_the_draft() {
        use std::os::unix::fs::PermissionsExt;
        let Some(dir) = alone("a_clipboard_image_that_cannot_be_saved_says_so_and_keeps_the_draft") else { return };
        let script = dir.join("bin/wl-paste");
        let clipboard = |types: &str| {
            let _ = std::fs::create_dir(dir.join("bin"));
            let body = format!("#!/bin/sh\n[ \"$1\" = --list-types ] && echo {types} || printf pixels\n");
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let in_the_way = dir.join("a file");
        std::fs::write(&in_the_way, b"").unwrap();
        let mut fixture = Fixture::new(&in_the_way);
        fixture.write("look at these");

        clipboard("image/png");
        fixture.with(|composer, cx| composer.paste_attachments(cx));
        fixture.until("the error", |fixture| !fixture.error().is_empty());
        assert!(fixture.error().starts_with("Not attached: the image could not be saved ("), "{}", fixture.error());
        assert!(!fixture.with(|composer, _| composer.clipboard_notice));
        assert_eq!(fixture.draft(), ("look at these".to_owned(), 2));

        fixture.with(|composer, _| composer.dir = dir.join("images"));
        fixture.with(|composer, cx| composer.paste_attachments(cx));
        fixture.until("the image", |fixture| {
            fixture.with(|composer, _| composer.draft.attachments.last().is_some_and(|image| image.path.is_some()))
        });

        clipboard("text/plain");
        fixture.with(|composer, cx| composer.paste_attachments(cx));
        fixture.until("the notice", |fixture| fixture.with(|composer, _| composer.clipboard_notice));
        assert_eq!(fixture.draft(), ("look at these".to_owned(), 3));
    }

    /// `wl-paste` is a script of the test's own, which answers once there is a file `go`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_draft_waits_for_the_clipboard_to_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let Some(dir) = alone("a_draft_waits_for_the_clipboard_to_be_read") else { return };
        std::fs::create_dir(dir.join("bin")).unwrap();
        let (script, go) = (dir.join("bin/wl-paste"), dir.join("go"));
        let clipboard = |types: &str| {
            let _ = std::fs::remove_file(&go);
            let wait = format!("while [ ! -e '{}' ]; do sleep 0.02; done", go.display());
            let body = format!("#!/bin/sh\n{wait}\n[ \"$1\" = --list-types ] && echo {types} || printf pixels\n");
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let mut fixture = Fixture::new(&dir.join("images"));
        let other = fixture.other();
        fixture.store.set_draft(FIRST, "look at this");

        clipboard("image/png");
        fixture.with(|composer, cx| {
            composer.sync(cx);
            composer.paste_attachments(cx);
            composer.send(cx);
        });
        assert_eq!(fixture.draft(), ("look at this".to_owned(), 1));
        std::fs::write(&go, b"").unwrap();
        fixture.saved();
        assert_eq!(fixture.draft(), ("look at this".to_owned(), 1));

        clipboard("text/plain");
        fixture.with(|composer, cx| composer.paste_attachments(cx));
        assert_eq!(fixture.draft().1, 2);
        fixture.open(&other);
        std::fs::write(&go, b"").unwrap();
        fixture.until("the notice", |fixture| fixture.with(|composer, _| composer.clipboard_notice));
        assert_eq!(fixture.draft().1, 0);
        fixture.open(FIRST);
        assert_eq!(fixture.draft(), ("look at this".to_owned(), 1));

        clipboard("image/png");
        fixture.with(|composer, cx| {
            composer.paste_attachments(cx);
            let id = composer.draft.attachments[1].id.clone();
            composer.change(&ComposerEvent::Remove(id), cx);
        });
        std::fs::write(&go, b"").unwrap();
        let images = |dir: &Path| std::fs::read_dir(dir.join("images")).map(|files| files.count()).unwrap_or(0);
        fixture.until("the second image", |_| images(&dir) == 2);
        let start = Instant::now();
        fixture.until("the paste", |_| start.elapsed() > Duration::from_millis(300));
        assert_eq!(fixture.draft().1, 1, "what was removed while it was read stays removed");
        fixture.with(|composer, cx| composer.send(cx));
        assert_eq!(fixture.sent(FIRST, "look at this").0, 1);
        assert_eq!(fixture.draft(), (String::new(), 0));
    }

    /// Whichever way they come, and in whichever order.
    #[test]
    fn a_message_takes_a_hundred_attachments_and_no_folder() {
        let Some(dir) = alone("a_message_takes_a_hundred_attachments_and_no_folder") else { return };
        let files: Vec<PathBuf> = (0..MAX_FILES + 2).map(|n| dir.join(format!("{n}.txt"))).collect();
        files.iter().for_each(|file| std::fs::write(file, b"text").unwrap());
        let over = |n: &str| format!("Not attached: {n} over the 100 that go in one message");
        let picture = PastedImage { bytes: Arc::from(&b"pixels"[..]), mime: "image/png".into() };
        let images = |n: usize| ComposerEvent::Images(vec![picture.clone(); n]);
        let mut fixture = Fixture::new(&dir.join("images"));

        fixture.with(|composer, cx| composer.stage_files_in(FIRST, files.clone(), cx));
        assert_eq!((fixture.draft().1, fixture.error()), (MAX_FILES, over("2 files")));
        fixture.with(|composer, cx| composer.change(&images(1), cx));
        assert_eq!((fixture.draft().1, fixture.error()), (MAX_FILES, over("1 file")));
        fixture.store.clear_error();
        fixture.with(|composer, cx| {
            let id = composer.await_files(cx);
            composer.files_arrived(&id, FIRST, files[..1].to_vec(), cx);
        });
        assert_eq!((fixture.draft().1, fixture.error()), (MAX_FILES, over("1 file")));
        fixture.with(|composer, cx| {
            composer.send(cx);
        });
        let mine = |fixture: &Fixture| {
            let state = fixture.store.state();
            state.messages[FIRST].iter().filter(|row| row.temp_guid.is_some()).map(|row| row.attachments.len()).sum()
        };
        let sent: usize = mine(&fixture);
        assert_eq!(sent, MAX_FILES);

        // Another conversation's draft, and pictures that are still being saved.
        let other = fixture.other();
        fixture.with(|composer, cx| {
            composer.change(&images(2), cx);
            composer.stage_files_in(FIRST, files[..99].to_vec(), cx);
            composer.stage_files_in(&other, vec![dir.clone(), files[0].clone()], cx);
        });
        assert_eq!((fixture.draft().1, fixture.error()), (MAX_FILES, "Not attached: 1 folder".to_owned()));
        fixture.open(&other);
        assert_eq!(fixture.draft().1, 1);
    }

    /// File pickers that stay open until the test answers them.
    #[derive(Clone, Default)]
    struct Pickers(std::rc::Rc<std::cell::RefCell<Vec<OpenCallback>>>);

    impl ChromeServices for Pickers {
        fn set_menus(&self, _: &mut App, _: Vec<nd::components::Menu>) {}
        fn show_context_menu(&self, _: &mut App, _: WindowId, _: nd_ui::NodeId, _: f32, _: f32, _: ContextMenu) {}
        fn alert(&self, _: &mut App, _: WindowId, _: nd::components::Alert, _: AlertCallback) {}
        fn open_dialog(&self, _: &mut App, _: WindowId, _: OpenDialog, done: OpenCallback) {
            self.0.borrow_mut().push(done);
        }
        fn save_dialog(&self, _: &mut App, _: WindowId, _: nd::components::SaveDialog, _: SaveCallback) {}
    }

    #[test]
    fn a_draft_waits_for_the_file_picker() {
        let Some(dir) = alone("a_draft_waits_for_the_file_picker") else { return };
        let mut fixture = Fixture::new(&dir);
        let pickers = Pickers::default();
        fixture.app.set_global(Chrome(std::rc::Rc::new(pickers.clone())));
        fixture.store.set_draft(FIRST, "look at this");
        fixture.with(|composer, cx| composer.sync(cx));
        let composer = fixture.composer.clone();
        fixture.app.open_window(nd::test::Size { width: 80., height: 60. }, |window, cx| {
            composer.update(cx, |composer, cx| {
                composer.choose_files(window, cx);
                composer.choose_files(window, cx);
                composer.send(cx);
            });
            cx.new(|_| Blank)
        });
        assert_eq!(fixture.draft(), ("look at this".to_owned(), 2));
        let answer = |fixture: &mut Fixture, paths| {
            let done = pickers.0.borrow_mut().remove(0);
            done(paths, &mut fixture.app);
        };
        answer(&mut fixture, None);
        assert_eq!(fixture.draft(), ("look at this".to_owned(), 1));
        fixture.with(|composer, cx| composer.send(cx));
        answer(&mut fixture, Some(vec![dir.join("a.txt"), dir.join("b.txt")]));
        assert_eq!(fixture.draft(), ("look at this".to_owned(), 2));
        fixture.with(|composer, cx| composer.send(cx));
        assert_eq!(fixture.sent(FIRST, "look at this").0, 1);
        assert_eq!(fixture.draft(), (String::new(), 0));
    }

    struct Blank;

    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[test]
    fn attachments_stay_with_the_conversation_they_were_attached_in() {
        let Some(dir) = alone("attachments_stay_with_the_conversation_they_were_attached_in") else { return };
        let mut fixture = Fixture::new(&dir);
        let other = fixture.other();
        fixture.write("for the first");
        fixture.open(&other);
        assert_eq!(fixture.draft().1, 0);
        fixture.open(FIRST);
        assert_eq!(fixture.draft(), ("for the first".to_owned(), 2));
        fixture.saved();

        fixture.with(|composer, cx| composer.send(cx));
        fixture.open(&other);
        fixture.until("the send", |fixture| fixture.sent(FIRST, "for the first") == (1, 2));
        assert_eq!(fixture.sent(&other, "for the first"), (0, 0));
        fixture.open(FIRST);
        assert_eq!(fixture.draft(), (String::new(), 0));
    }

    /// `wl-paste` is a script of the test's own.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_pasted_attachment_goes_to_the_conversation_it_was_pasted_in() {
        use std::os::unix::fs::PermissionsExt;
        let Some(dir) = alone("a_pasted_attachment_goes_to_the_conversation_it_was_pasted_in") else { return };
        std::fs::create_dir(dir.join("bin")).unwrap();
        let script = dir.join("bin/wl-paste");
        std::fs::write(&script, "#!/bin/sh\n[ \"$1\" = --list-types ] && echo image/png || printf pixels\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut fixture = Fixture::new(&dir.join("images"));
        let other = fixture.other();
        fixture.with(|composer, cx| composer.paste_attachments(cx));
        fixture.open(&other);
        let on_disk = |dir: &Path| std::fs::read_dir(dir.join("images")).map(|files| files.count()).unwrap_or(0);
        fixture.until("the image", |_| on_disk(&dir) == 1);
        let start = Instant::now();
        fixture.until("the paste", |_| start.elapsed() > Duration::from_millis(300));
        assert_eq!(fixture.draft().1, 0);
        fixture.open(FIRST);
        assert_eq!(fixture.draft().1, 1);

        fixture.with(|composer, cx| composer.paste_attachments(cx));
        fixture.open(&other);
        crate::rt::handle().block_on(fixture.store.delete_chat(FIRST));
        fixture.until("the error", |fixture| !fixture.error().is_empty());
        assert_eq!(fixture.error(), "Not attached: the conversation is gone");
        assert_eq!(fixture.draft().1, 0);
    }

    #[test]
    fn a_draft_with_an_attachment_cannot_be_scheduled() {
        let Some(dir) = alone("a_draft_with_an_attachment_cannot_be_scheduled") else { return };
        let mut fixture = Fixture::new(&dir);
        let before = fixture.store.state().scheduled.len();
        let at = ui::now_ms() + 3_600_000;
        fixture.write("see you then");
        fixture.with(|composer, cx| composer.schedule_at(at, cx));
        fixture.saved();
        fixture.with(|composer, cx| composer.schedule_at(at, cx));
        let start = Instant::now();
        fixture.until("a schedule", |_| start.elapsed() > Duration::from_millis(300));
        fixture.with(|composer, cx| composer.sync(cx));
        assert_eq!(fixture.draft(), ("see you then".to_owned(), 2));
        assert_eq!(fixture.store.state().scheduled.len(), before);
        assert!(!fixture.with(|composer, cx| composer.plus_offers(cx).2));

        fixture.with(|composer, cx| {
            for attachment in composer.draft.attachments.clone() {
                composer.change(&ComposerEvent::Remove(attachment.id), cx);
            }
            assert!(composer.plus_offers(cx).2);
            composer.schedule_at(at, cx);
        });
        fixture.until("the schedule", |fixture| fixture.store.state().scheduled.len() == before + 1);
    }

    #[test]
    fn a_gif_that_does_not_download_leaves_the_picker_as_it_was() {
        let Some(dir) = alone("a_gif_that_does_not_download_leaves_the_picker_as_it_was") else { return };
        let mut fixture = Fixture::new(&dir);
        fixture.write("and a gif");
        let nowhere = "http://127.0.0.1:1/x.gif".to_owned();
        let gif = Gif { id: "x".into(), preview_url: nowhere.clone(), gif_url: nowhere, width: 2, height: 2 };
        fixture.with(|composer, cx| {
            composer.popover = Popover::Gif;
            (composer.gif.query, composer.gif.items) = ("cat".into(), vec![gif.clone()]);
            composer.pick_gif(gif, cx);
        });
        fixture.until("the error", |fixture| !fixture.error().is_empty());
        assert!(fixture.error().starts_with("Not sent: the GIF could not be downloaded ("), "{}", fixture.error());
        fixture.with(|composer, _| {
            assert!(composer.popover == Popover::Gif);
            assert_eq!((composer.gif.query.as_ref(), composer.gif.items.len()), ("cat", 1));
        });
        assert_eq!(fixture.draft(), ("and a gif".to_owned(), 2));
    }
}
