//! The message field under the thread: nd's `composer` (the platform's text view, growing to
//! eight lines, Return sends, pasted and dropped files stage), with the reply and edit banners,
//! the scheduled sends, and the GIF, effect and send-later popovers around it. A keystroke only
//! calls `set_draft`, which wakes nothing but the draft's own watchers.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use messages_core::conversations::{conversation_guid, conversation_messages};
use messages_core::format::{format_scheduled_for, parse_schedule_time};
use messages_core::gifs::{Gif, KlipyClient, download_gif, favorite_gifs};
use messages_core::{Message, Service};
use nd::components::forms::PastedImage;
use nd::components::media::COMPOSER_ROW;
use nd::prelude::*;

use crate::actions::*;
use crate::bridge::{self, Bridge, Topic};
use crate::ui;

const GIF_CELL: f32 = 84.;
const GIF_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(300);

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

/// A message as it was when it was sent.
struct Leaving {
    store: messages_core::MessagesStore,
    chat: String,
    /// What comes back when it cannot go.
    draft: Draft,
    out: Outgoing,
    reply_to: Option<String>,
    effect: Option<&'static str>,
}

pub struct Composer {
    chat: Option<String>,
    draft: Draft,
    /// What is attached in the conversations that are not open.
    staged: HashMap<String, Draft>,
    /// Messages that left the field, in order: the first one's pasted images are being written to
    /// disk while `saving`.
    leaving: VecDeque<Leaving>,
    saving: bool,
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
            leaving: VecDeque::new(),
            saving: false,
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
        }
    }

    /// Follows the selected conversation and loads drafts the store changed (a send clears
    /// one, starting an edit fills it).
    fn sync(&mut self, cx: &mut Context<Self>) {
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
        self.draft.apply(event);
        if let ComposerEvent::Edited(text) = event
            && let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone())
            && text.as_ref() != self.last_draft
        {
            self.last_draft = text.to_string();
            store.set_draft(&chat, text);
        }
        cx.notify();
    }

    pub fn stage_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.draft.apply(&ComposerEvent::Files(paths));
        cx.notify();
    }

    /// Stages `paths` in the draft of `chat`, where they were asked for, which need not be the
    /// open one any more.
    fn stage_files_in(&mut self, chat: &str, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some(store) = bridge::store(cx) else { return };
        let conversation = |chat: &str| conversation_guid(&store.state().grouping, chat).to_owned();
        let chat = conversation(chat);
        if self.chat.as_deref().map(conversation).as_ref() == Some(&chat) {
            self.stage_files(paths, cx);
        } else if store.state().chat(&chat).is_some() {
            let mut draft = self.take_staged(&chat, conversation).unwrap_or_default();
            draft.apply(&ComposerEvent::Files(paths));
            self.staged.insert(chat, draft);
        } else {
            store.report("Not attached: the conversation is gone".to_owned());
        }
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(chat)) = (bridge::store(cx), self.chat.clone()) else { return };
        let editing = store.state().editing.get(&chat).cloned();
        let draft = self.draft.clone();
        let Some(out) = self.draft.apply(&ComposerEvent::Send) else { return };
        let effect = self.effect.take();
        self.last_draft = String::new();
        if let Some(target) = editing {
            // An edit takes none, so they wait for the next message.
            self.draft.attachments = out.attachments;
            if let Some(text) = out.text {
                let (edit, chat) = (store.clone(), chat.clone());
                crate::rt::detach(async move { edit.edit(&chat, &target, &text).await });
            }
            store.set_editing(&chat, None);
        } else {
            let (_, reply_to) = store.clear_composer(&chat, out.text.is_some());
            self.leaving.push_back(Leaving { store, chat, draft, out, reply_to, effect });
            self.send_leaving(cx);
        }
        cx.notify();
    }

    /// Sends what left the field, one message after the other, each once its pasted images are in
    /// the attachment cache, where they are sent from.
    fn send_leaving(&mut self, cx: &mut Context<Self>) {
        while !self.saving
            && let Some(mut message) = self.leaving.pop_front()
        {
            if message.out.attachments.iter().all(|attachment| attachment.path.is_some()) {
                message.deliver();
                continue;
            }
            self.saving = true;
            let saved = save_images(self.dir.clone(), message.out.attachments.clone());
            crate::rt::spawn_for(cx.weak_entity(), saved, move |this, saved, cx| {
                this.saving = false;
                match saved {
                    Ok(attachments) => {
                        message.out.attachments = attachments;
                        message.deliver();
                    }
                    Err(error) => {
                        message.store.report(format!("Not sent: the image could not be saved ({error})"));
                        this.bring_back(message);
                    }
                }
                this.send_leaving(cx);
                cx.notify();
            });
        }
    }

    /// Puts a message that could not go back in its conversation's draft, in front of what was
    /// written there since.
    fn bring_back(&mut self, message: Leaving) {
        let Leaving { store, chat, mut draft, reply_to, effect, .. } = message;
        let conversation = |chat: &str| conversation_guid(&store.state().grouping, chat).to_owned();
        let chat = conversation(&chat);
        let open = self.chat.as_deref().map(conversation).as_ref() == Some(&chat);
        let since = if open {
            std::mem::take(&mut self.draft)
        } else {
            self.take_staged(&chat, conversation).unwrap_or_default()
        };
        for attachment in since.attachments {
            if let Some(path) = attachment.path {
                draft.attach(path);
            } else if let Some(bytes) = attachment.bytes {
                let mime = format!("image/{}", attachment.name.rsplit('.').next().unwrap_or("png")).into();
                draft.apply(&ComposerEvent::Images(vec![PastedImage { bytes, mime }]));
            }
        }
        if store.state().editing.contains_key(&chat) {
            store.set_editing(&chat, None);
        }
        let written = store.state().drafts.get(&chat).cloned().unwrap_or_default();
        let text = [draft.text.as_ref(), written.as_str()]
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        store.set_draft(&chat, &text);
        if reply_to.is_some() && !store.state().replying_to.contains_key(&chat) {
            store.set_replying_to(&chat, reply_to.as_deref());
        }
        if open {
            draft.text = text.clone().into();
            self.last_draft = text;
            self.draft = draft;
            self.effect = self.effect.or(effect);
        } else if !draft.attachments.is_empty() {
            self.staged.insert(chat, draft);
        }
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
        let Some(chat) = self.chat.clone() else { return };
        let pasted = messages_core::clipboard::clipboard_attachments(self.dir.clone());
        crate::rt::spawn_for(cx.weak_entity(), pasted, move |this, pasted, cx| {
            match pasted {
                Ok(paths) if paths.is_empty() => {
                    this.clipboard_notice = true;
                    let weak = cx.weak_entity();
                    crate::rt::after(std::time::Duration::from_millis(2500), move |cx| {
                        weak.update(cx, |this, cx| {
                            this.clipboard_notice = false;
                            cx.notify();
                        });
                    });
                }
                Ok(paths) => this.stage_files_in(&chat, paths, cx),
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
        let text = self.draft.text.to_string();
        self.popover = Popover::None;
        cx.notify();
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
        let Some(chat) = self.chat.clone() else { return };
        let dialog = OpenDialog::file().multiple().title("Attach Files");
        let weak = cx.weak_entity();
        window.open_dialog(cx, dialog, {
            move |paths, cx| {
                if let Some(paths) = paths {
                    weak.update(cx, |this, cx| this.stage_files_in(&chat, paths, cx));
                }
            }
        });
    }

    /// What the "+" offers in the open conversation: GIFs, effects, send later.
    fn plus_offers(&self, cx: &App) -> (bool, bool, bool) {
        let Some(store) = bridge::store(cx) else { return (false, false, false) };
        let state = store.state();
        let sms = self.chat.as_deref().and_then(|c| state.chat(c)).is_some_and(|c| c.service != Service::IMessage);
        let editing = self.chat.as_ref().is_some_and(|c| state.editing.contains_key(c));
        (
            self.klipy.is_some(),
            state.capabilities.effects && !sms && !editing,
            state.capabilities.scheduled_messages && !self.draft.text.trim().is_empty(),
        )
    }

    /// The "+": a menu over the button, one row per thing to add, each opening its panel beside the
    /// field. AppKit's menu on macOS as in Messages, the look's own elsewhere (WinUI's
    /// MenuFlyout, libadwaita's popover menu).
    fn plus_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (klipy, effects, can_schedule) = self.plus_offers(cx);
        let mut menu = ContextMenu::default()
            .above()
            .show_icons()
            .entry(MenuItem::action("Photos and Files\u{2026}", ChooseFiles).icon(Icon::Image));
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
        let menu =
            menu.separator().entry(MenuItem::action("Attach by Path\u{2026}", AttachByPath).icon(Icon::FileText));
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
        self.stage_files(vec![path], cx);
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

impl Leaving {
    fn deliver(self) {
        if let Some(text) = &self.out.text {
            self.store.send_text(&self.chat, text, self.reply_to, self.effect);
        }
        for path in self.out.attachments.into_iter().filter_map(|attachment| attachment.path) {
            self.store.send_attachment(&self.chat, &path, None);
        }
    }
}

/// The attachments with the pasted images among them written to `dir`.
pub(crate) async fn save_images(dir: PathBuf, mut attachments: Vec<Attachment>) -> std::io::Result<Vec<Attachment>> {
    let now = ui::now_ms();
    for attachment in attachments.iter_mut().filter(|attachment| attachment.path.is_none()) {
        let Some(bytes) = &attachment.bytes else { continue };
        let path = dir.join(format!("pasted-{now}-{}-{}", attachment.id, attachment.name));
        tokio::fs::create_dir_all(&dir).await?;
        tokio::fs::write(&path, bytes).await?;
        attachment.path = Some(path);
    }
    Ok(attachments)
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

        v_flex()
            .id("composer-area")
            .w_full()
            .flex_none()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &EditLast, _, cx| {
                if !this.edit_last(cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &PasteAttachments, _, cx| this.paste_attachments(cx)))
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
            .children(scheduled_rows)
            .children(reply_banner)
            .children(edit_banner)
            .when(self.clipboard_notice, |col| {
                col.child(
                    text("Nothing to attach on the clipboard")
                        .text_size(theme.type_scale.caption)
                        .text_color(theme.text.tertiary)
                        .px_4(),
                )
            })
            .child(
                // Messages' bar, measured: the plus button 11 pt from the pane's edge and the
                // window's bottom (the menu's 1 pt anchor sits before it).
                h_flex().pl(px(10.)).pr(px(11.)).py(px(11.)).items_end().child(extras).child(
                    composer("composer", &self.draft)
                        .placeholder(placeholder)
                        .when(is_editing, |composer| {
                            composer.send_icon(Icon::symbolic("object-select-symbolic", Icon::CircleCheck), "Save Edit")
                        })
                        .when_some(sms_fill, |composer, fill| composer.send_fill(fill))
                        .flex_1()
                        .on_event(cx.listener(|this, e: &ComposerEvent, window, cx| this.event(e, window, cx))),
                ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use messages_core::demo::DemoTransport;
    use messages_core::{MessagesStore, StoreOptions};
    use nd::test::TestApp;

    const RUN: &str = "MESSAGES_TEST_COMPOSER_DIR";
    const FIRST: &str = "iMessage;-;+14155550134";

    /// Runs the test `name` again in a process of its own, with an empty directory: what comes
    /// back from tokio waits in one queue per process, which other tests fill too. `None` is
    /// the outer run, where the work is done by then.
    fn alone(name: &str) -> Option<PathBuf> {
        alone_in("composer", name)
    }

    pub(crate) fn alone_in(module: &str, name: &str) -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os(RUN) {
            return Some(dir.into());
        }
        let dir = std::env::temp_dir().join(format!("messages-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::tests::{name}")])
            .env(RUN, &dir)
            .env("PATH", format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap_or_default()))
            .env("WAYLAND_DISPLAY", "none")
            .env("XDG_CACHE_HOME", &dir)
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
                composer.draft.apply(&ComposerEvent::Images(vec![image.clone(), image]));
            });
        }

        fn draft(&mut self) -> (String, usize) {
            self.with(|composer, _| (composer.draft.text.to_string(), composer.draft.attachments.len()))
        }

        /// How many messages with `text`, and how many pasted images, `chat` has.
        fn sent(&self, chat: &str, text: &str) -> (usize, usize) {
            let state = self.store.state();
            let rows = state.messages.get(chat).map(|rows| rows.to_vec()).unwrap_or_default();
            let images = rows.iter().flat_map(|row| &row.attachments).filter(|file| file.name.ends_with("Pasted image.png"));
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
    fn a_pasted_image_that_cannot_be_saved_keeps_the_message_from_going() {
        let Some(dir) = alone("a_pasted_image_that_cannot_be_saved_keeps_the_message_from_going") else { return };
        let in_the_way = dir.join("a file");
        std::fs::write(&in_the_way, b"").unwrap();
        let mut fixture = Fixture::new(&in_the_way);
        fixture.write("look at these");
        fixture.with(|composer, cx| composer.send(cx));
        assert_eq!(fixture.draft(), (String::new(), 0), "while they are being written");
        fixture.until("the error", |fixture| !fixture.error().is_empty());
        assert!(fixture.error().starts_with("Not sent: the image could not be saved ("), "{}", fixture.error());
        assert_eq!(fixture.draft(), ("look at these".to_owned(), 2));
        assert_eq!(fixture.sent(FIRST, "look at these"), (0, 0));

        fixture.with(|composer, _| composer.dir = dir.join("images"));
        fixture.with(|composer, cx| composer.send(cx));
        fixture.until("the send", |fixture| fixture.sent(FIRST, "look at these") == (1, 2));
        assert_eq!(fixture.draft(), (String::new(), 0));
        assert_eq!(std::fs::read_dir(dir.join("images")).unwrap().count(), 2);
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
        fixture.until("the image", |fixture| fixture.draft().1 == 3);

        clipboard("text/plain");
        fixture.with(|composer, cx| composer.paste_attachments(cx));
        fixture.until("the notice", |fixture| fixture.with(|composer, _| composer.clipboard_notice));
        assert_eq!(fixture.draft(), ("look at these".to_owned(), 3));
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

        fixture.with(|composer, cx| composer.send(cx));
        fixture.open(&other);
        fixture.until("the send", |fixture| fixture.sent(FIRST, "for the first") == (1, 2));
        assert_eq!(fixture.sent(&other, "for the first"), (0, 0));
        fixture.open(FIRST);
        assert_eq!(fixture.draft(), (String::new(), 0));
    }

    #[test]
    fn what_was_in_the_draft_at_the_click_is_what_goes() {
        let Some(dir) = alone("what_was_in_the_draft_at_the_click_is_what_goes") else { return };
        let mut fixture = Fixture::new(&dir);
        let other = fixture.other();
        fixture.write("the first");
        let quoted = fixture.store.state().messages[FIRST].last().unwrap().guid.clone();
        fixture.store.set_replying_to(FIRST, Some(&quoted));
        fixture.with(|composer, cx| composer.send(cx));
        fixture.write("the second");
        fixture.with(|composer, cx| composer.send(cx));
        fixture.write("still writing");
        fixture.open(&other);
        fixture.until("both", |fixture| fixture.sent(FIRST, "the second").0 == 1);
        fixture.until("their images", |fixture| fixture.sent(FIRST, "").1 >= 4);
        assert_eq!(fixture.sent(FIRST, "the first"), (1, 4));
        assert_eq!(fixture.sent(FIRST, "still writing").0, 0);
        {
            let state = fixture.store.state();
            let row = |text: &str| state.messages[FIRST].iter().position(|row| row.text == text).unwrap();
            assert!(row("the first") < row("the second"));
            assert_eq!(state.messages[FIRST][row("the first")].reply_to.as_ref(), Some(&quoted));
            assert_eq!(state.messages[FIRST][row("the second")].reply_to, None);
        }
        fixture.open(FIRST);
        assert_eq!(fixture.draft(), ("still writing".to_owned(), 2));
    }

    #[test]
    fn a_send_that_fails_brings_its_draft_back_with_what_was_written_since() {
        let Some(dir) = alone("a_send_that_fails_brings_its_draft_back_with_what_was_written_since") else { return };
        let in_the_way = dir.join("a file");
        std::fs::write(&in_the_way, b"").unwrap();
        let mut fixture = Fixture::new(&in_the_way);
        let other = fixture.other();
        fixture.write("look at these");
        fixture.with(|composer, cx| composer.send(cx));
        fixture.write("and this");
        fixture.open(&other);
        fixture.until("the error", |fixture| !fixture.error().is_empty());
        assert_eq!(fixture.draft(), (String::new(), 0));
        fixture.open(FIRST);
        assert_eq!(fixture.draft(), ("look at these\nand this".to_owned(), 4));
        let ids: std::collections::HashSet<_> =
            fixture.with(|composer, _| composer.draft.attachments.iter().map(|a| a.id.clone()).collect());
        assert_eq!(ids.len(), 4);
        assert_eq!(fixture.sent(FIRST, "look at these"), (0, 0));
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
