//! A new conversation: recipients in a To: row, suggestions from contacts and existing
//! one-to-one chats, the first message, send. Shown in place of the conversation; Escape or a
//! successful send closes it.

use std::path::PathBuf;

use messages_core::format::format_address;
use messages_core::store::SEND_UNCONFIRMED;
use messages_core::{NewMessage, NotStarted, Recipient};
use nd::components::media::ATTACHMENT_THUMB;
use nd::prelude::*;

use crate::bridge;
use crate::composer::Composer;
use crate::root::Root;

const UNCONFIRMED: &str = "The text may already have been sent. Check the conversation before you send it again.";
const WANTS_TEXT: &str = "Write a message to send with the files";
const FIELD: &str = "new-chat-composer";
/// Three rows of attachments, and enough of the fourth to see that there is one.
const FILES_HEIGHT: f32 = 160.;

pub fn is_address(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    if value.contains('@') {
        let mut parts = value.splitn(2, '@');
        let (local, domain) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        return !local.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && !domain.contains(' ');
    }
    let digits = value.chars().filter(|c| c.is_ascii_digit()).count();
    digits >= 6 && value.chars().all(|c| c.is_ascii_digit() || matches!(c, '+' | ' ' | '(' | ')' | '-'))
}

/// Emails lowercased and trimmed, phone numbers as digits with their leading +.
pub fn normalize(value: &str) -> String {
    if value.contains('@') {
        value.trim().to_lowercase()
    } else {
        value.chars().filter(|c| c.is_ascii_digit() || *c == '+').collect()
    }
}

pub struct NewChat {
    /// The To: field takes focus on the first frame.
    focus: bool,
    root: WeakEntity<Root>,
    query: SharedString,
    /// The first message and its files.
    composer: Entity<Composer>,
    _composer: Subscription,
    recipients: Vec<Recipient>,
    pub(crate) busy: bool,
    /// The answer to a try was lost. A later try that is refused says nothing about that one.
    unconfirmed: bool,
    /// Why the last try did not start one, as far as the store knows.
    error: Option<String>,
    /// The message as it was last given to the store to keep, once a try did not start a conversation.
    kept: Option<NewMessage>,
    /// Counts what was given to the store. Only its last answer says where the files are.
    keeping: u64,
}

impl NewChat {
    pub fn new(root: WeakEntity<Root>, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(Composer::for_new_chat);
        let watch = cx.observe(&composer, |this, _, cx| {
            this.keep(cx);
            cx.notify();
        });
        Self {
            focus: true,
            root,
            query: SharedString::default(),
            composer,
            _composer: watch,
            recipients: Vec::new(),
            busy: false,
            unconfirmed: false,
            error: None,
            kept: None,
            keeping: 0,
        }
    }

    /// What a run before this one could not send, as it was written.
    pub fn again(root: WeakEntity<Root>, message: NewMessage, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new(root, cx);
        this.composer.update(cx, |composer, _| {
            composer.draft.text = message.text.clone().into();
            message.files.iter().for_each(|file| composer.draft.attach(file.clone()));
        });
        this.recipients = message.recipients.clone();
        this.unconfirmed = message.asked;
        this.kept = Some(message);
        this
    }

    /// Cancelling one that was sent throws away what New Message would show again.
    pub fn cancel_label(&self) -> &'static str {
        if self.kept.is_some() && !self.busy { "Discard" } else { "Cancel" }
    }

    fn message(&self, cx: &App) -> NewMessage {
        let draft = &self.composer.read(cx).draft;
        NewMessage {
            recipients: self.recipients.clone(),
            text: draft.text.to_string(),
            files: draft.attachments.iter().filter_map(|file| file.path.clone()).collect(),
            asked: self.unconfirmed,
        }
    }

    /// Has the store keep what was changed since the last try.
    fn keep(&mut self, cx: &mut Context<Self>) {
        let Some(store) = bridge::store(cx).filter(|_| self.kept.is_some() && !self.busy) else { return };
        let message = self.message(cx);
        if self.kept.as_ref() == Some(&message) {
            return;
        }
        self.kept = Some(message.clone());
        self.keeping += 1;
        let (turn, before) = (self.keeping, message.files.clone());
        crate::rt::spawn_for(cx.weak_entity(), store.keep_new_message(message), move |this, kept, cx| {
            if this.keeping != turn {
                return;
            }
            match kept {
                Ok(Some(message)) => this.moved(&before, message, cx),
                Ok(None) => {}
                Err(error) => this.error = Some(format!("The change is not saved: {error}")),
            }
            cx.notify();
        });
    }

    /// The files are the ones in `message` from here on, in the place of those at `before`.
    fn moved(&mut self, before: &[PathBuf], message: NewMessage, cx: &mut Context<Self>) {
        self.composer.update(cx, |composer, cx| {
            let files = composer.draft.attachments.iter_mut().filter_map(|file| file.path.as_mut());
            for (file, (from, to)) in files.zip(before.iter().zip(&message.files)) {
                if file == from {
                    file.clone_from(to);
                }
            }
            cx.notify();
        });
        self.kept = Some(message);
    }

    /// While the message is being sent the recipients are those it goes to.
    fn add(&mut self, address: String, name: Option<String>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if !self.recipients.iter().any(|r| r.address == address) {
            self.recipients.push(Recipient { address, name });
            self.keep(cx);
        }
        self.query = SharedString::default();
        cx.notify();
    }

    fn suggestions(&self, cx: &App) -> Vec<Recipient> {
        let needle = self.query.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        let Some(store) = bridge::store(cx) else { return Vec::new() };
        let state = store.state();
        let chosen: std::collections::HashSet<&str> = self.recipients.iter().map(|r| r.address.as_str()).collect();
        let mut out: Vec<Recipient> = Vec::new();
        for contact in state.contacts.iter() {
            for address in &contact.addresses {
                if !chosen.contains(address.as_str())
                    && (contact.name.to_lowercase().contains(&needle) || address.to_lowercase().contains(&needle))
                {
                    out.push(Recipient {
                        address: address.clone(),
                        name: Some(contact.name.clone()).filter(|name| !name.is_empty()),
                    });
                }
            }
        }
        for chat in state.chats.iter().filter(|c| !c.is_group) {
            for handle in &chat.participants {
                if chosen.contains(handle.address.as_str()) || out.iter().any(|r| r.address == handle.address) {
                    continue;
                }
                let name = handle.name.clone().unwrap_or_default();
                if name.to_lowercase().contains(&needle) || handle.address.to_lowercase().contains(&needle) {
                    out.push(Recipient { address: handle.address.clone(), name: handle.name.clone() });
                }
            }
        }
        out.truncate(8);
        out
    }

    /// Return in the To: field: the first suggestion, else the typed address when it is one.
    fn commit_query(&mut self, cx: &mut Context<Self>) {
        if let Some(first) = self.suggestions(cx).into_iter().next() {
            self.add(first.address, first.name, cx);
        } else if is_address(&self.query) {
            let address = normalize(&self.query);
            self.add(address, None, cx);
        }
    }

    pub fn attach_files(&mut self, paths: Vec<std::path::PathBuf>, cx: &mut Context<Self>) {
        if self.busy {
            self.error = Some("Not attached: the message is being sent".to_owned());
            cx.notify();
            return;
        }
        self.composer.update(cx, |composer, cx| composer.stage_in_new_chat(paths, cx));
    }

    fn event(&mut self, event: &ComposerEvent, cx: &mut Context<Self>) {
        // What is on its way stays as it was written.
        if self.busy {
            return;
        }
        match event {
            ComposerEvent::Send => self.send(cx),
            _ => self.composer.update(cx, |composer, cx| composer.change(event, cx)),
        }
        cx.notify();
    }

    /// What keeps the message from going: the server starts a conversation with a text alone.
    fn wants_text(&self, cx: &App) -> bool {
        let draft = &self.composer.read(cx).draft;
        draft.text.trim().is_empty() && !draft.attachments.is_empty()
    }

    fn ready(&self, cx: &App) -> bool {
        let composer = self.composer.read(cx);
        !self.busy && !self.recipients.is_empty() && !composer.draft.text.trim().is_empty() && composer.all_saved()
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(this)) = (bridge::store(cx), cx.weak_entity().upgrade()) else { return };
        if !self.ready(cx) {
            return;
        }
        let message = self.message(cx);
        let message = NewMessage { text: message.text.trim().to_owned(), ..message };
        self.busy = true;
        self.error = None;
        self.keeping += 1;
        cx.notify();
        if let Some(root) = self.root.upgrade() {
            let this = this.clone();
            root.update(cx, |root, cx| {
                root.unstarted = Some(this);
                cx.notify();
            });
        }
        crate::rt::spawn(store.create_chat(message), move |result, cx| {
            let shown = this.clone();
            this.update(cx, |this, cx| this.answered(&shown, result, cx));
        });
    }

    /// The conversation started, or everything stays as it was written for another try.
    fn answered(&mut self, this: &Entity<Self>, result: Result<(), NotStarted>, cx: &mut Context<Self>) {
        self.busy = false;
        cx.notify();
        let root = self.root.upgrade();
        let Err(NotStarted { message, why }) = result else {
            root.into_iter().for_each(|root| root.update(cx, |root, cx| root.finish_new_chat(this, cx)));
            return;
        };
        tracing::warn!("new chat: {}", messages_core::private::scrub(&why));
        if let Some(root) = root {
            root.update(cx, |root, cx| {
                cx.notify();
                if root.new_chat.as_ref() != Some(this) {
                    root.report(format!("{}. The message is in New Message.", why.trim_end_matches('.')), cx);
                }
            });
        }
        self.unconfirmed = message.asked;
        self.error = (why != SEND_UNCONFIRMED).then_some(why);
        let before = self.message(cx).files;
        self.moved(&before, message, cx);
    }

    /// The attachments, in rows that scroll: a hundred of them leave the field where it is.
    fn files(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let unsaved = self.composer.update(cx, |composer, cx| composer.unsaved_chips(FIELD, cx));
        let ready = self.composer.read(cx).draft.attachments.clone().into_iter().filter(|file| file.path.is_some());
        let chips: Vec<AnyElement> = ready.map(|file| self.chip(file, cx)).chain(unsaved).collect();
        (!chips.is_empty()).then(|| {
            v_flex()
                .id("new-chat-files")
                .max_h(px(FILES_HEIGHT))
                .overflow_y_scroll()
                .px_4()
                .pt_2()
                .child(h_flex().flex_wrap().gap_2().children(chips))
                .into_any_element()
        })
    }

    fn chip(&self, file: Attachment, cx: &mut Context<Self>) -> AnyElement {
        let id = file.id.clone();
        let thumb = match file.preview {
            Some(source) => image(source)
                .id(format!("{FIELD}.thumb.{id}"))
                .alt(file.name.clone())
                .size(px(ATTACHMENT_THUMB))
                .flex_none()
                .rounded_md()
                .into_any_element(),
            None => icon(Icon::File, 16.).into_any_element(),
        };
        h_flex()
            .id(format!("{FIELD}.chip.{id}"))
            .gap_1()
            .max_w(px(220.))
            .items_center()
            .child(thumb)
            .child(label(file.name.clone()).text_style(TextStyle::Caption1).tone(LabelTone::Secondary).min_w_0())
            .child(
                icon_button(format!("{FIELD}.remove.{id}"), Icon::X)
                    .disabled(self.busy)
                    .tooltip(format!("Remove {}", file.name))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.event(&ComposerEvent::Remove(id.clone()), cx);
                    })),
            )
            .into_any_element()
    }
}

impl Render for NewChat {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let adwaita = crate::ui::look(cx) == crate::ui::Look::Adwaita;
        if self.focus {
            if adwaita {
                window.focus("new-chat-to");
                self.focus = false;
            } else if crate::ui::focus_id(window, cx, "new-chat-to") {
                self.focus = false;
            }
        }
        let theme = cx.theme().clone();
        let suggestions = self.suggestions(cx);
        let fallback = (suggestions.is_empty() && is_address(&self.query)).then(|| normalize(&self.query));
        let notice = self.composer.read(cx).nothing_pasted(cx);
        let files = self.files(cx);
        // Without the files, which are drawn here: with them the field offers to send no text.
        let mut draft = self.composer.read(cx).draft.clone();
        draft.attachments.clear();
        let ready = self.ready(cx);
        let field_area = v_flex().id("new-chat-composer-area");
        let field_area = if self.busy {
            field_area
        } else {
            self.composer.update(cx, |_, cx| Composer::takes_pasted(field_area, cx))
        };
        let chips = self.recipients.iter().enumerate().map(|(index, r)| {
            let label_text = r.name.clone().unwrap_or_else(|| format_address(&r.address));
            h_flex()
                .id(format!("recipient-{index}"))
                .gap_1()
                .pl_2()
                .rounded_full()
                .bg(theme.accent_container.bg)
                .child(text(label_text.clone()).text_color(theme.accent_container.fg))
                .child(
                    icon_button(format!("remove-recipient-{index}"), Icon::X)
                        .disabled(self.busy)
                        .tooltip(format!("Remove {label_text}"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if !this.busy && index < this.recipients.len() {
                                this.recipients.remove(index);
                                this.keep(cx);
                                cx.notify();
                            }
                        })),
                )
        });
        let rows = suggestions.iter().map(|s| {
            let pick = s.clone();
            h_flex()
                .id(format!("suggestion-{}", s.address))
                .when(adwaita, |row| {
                    row.mx_2().rounded(theme.radius.md).hover(|style| style.bg(theme.hover(theme.surface.base)))
                })
                .gap_2()
                .px_4()
                .py_2()
                .on_tap(
                    cx.listener(move |this, _: &TapEvent, _, cx| this.add(pick.address.clone(), pick.name.clone(), cx)),
                )
                .child(avatar(Person::new(s.name.clone().unwrap_or_else(|| s.address.clone())), 32.))
                .child(
                    v_flex().child(text(s.name.clone().unwrap_or_else(|| format_address(&s.address)))).child(
                        text(format_address(&s.address))
                            .text_size(theme.type_scale.caption)
                            .text_color(theme.text.secondary),
                    ),
                )
        });
        v_flex()
            .id("new-chat-view")
            .size_full()
            .when(!adwaita, |view| {
                view.child(
                    h_flex()
                        .h(px(52.))
                        .px_4()
                        .gap_2()
                        .child(label("New Message").text_style(TextStyle::Headline).flex_1())
                        .child(button("new-chat-cancel", self.cancel_label()).disabled(self.busy).on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| {
                                if let Some(root) = this.root.upgrade() {
                                    root.update(cx, |root, cx| root.cancel_new_chat(cx));
                                }
                            }),
                        )),
                )
                .child(separator())
            })
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .flex_wrap()
                    .child(text("To:").text_color(theme.text.secondary))
                    .children(chips)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(180.))
                            .key_context("NewChatTo")
                            .on_action(cx.listener(|this, _: &crate::actions::RemoveLastRecipient, _, cx| {
                                // Backspace on an empty To: field takes the last recipient.
                                if this.busy {
                                } else if this.query.is_empty() && this.recipients.pop().is_some() {
                                    this.keep(cx);
                                    cx.notify();
                                } else {
                                    cx.propagate();
                                }
                            }))
                            .child(
                                text_field("new-chat-to")
                                    .text(self.query.clone())
                                    .placeholder("Name, phone number or email")
                                    .label("To")
                                    .disabled(self.busy)
                                    .flex_1()
                                    .min_w(px(180.))
                                    .on_change(cx.listener(|this, e: &TextChanged, _, cx| {
                                        this.query = e.text.clone();
                                        cx.notify();
                                    }))
                                    .on_submit(cx.listener(|this, _: &TextSubmitted, _, cx| this.commit_query(cx))),
                            ),
                    ),
            )
            .child(separator())
            .child(
                v_flex()
                    .id("new-chat-suggestions")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows)
                    .when_some(fallback, |col, address| {
                        let pick = address.clone();
                        col.child(
                            div()
                                .id("new-chat-fallback")
                                .px_4()
                                .py_2()
                                .on_tap(cx.listener(move |this, _: &TapEvent, _, cx| this.add(pick.clone(), None, cx)))
                                .child(text(format!("Message {}", format_address(&address)))),
                        )
                    })
                    .when(!adwaita && self.recipients.is_empty() && self.query.is_empty(), |col| {
                        col.child(
                            v_flex()
                                .items_center()
                                .pt_8()
                                .gap_1()
                                .child(label("Who Is This Going To?").text_style(TextStyle::Headline))
                                .child(label("Type a name, phone number or email above.").secondary()),
                        )
                    }),
            )
            .child(
                field_area
                    .children(
                        self.unconfirmed.then(|| label(UNCONFIRMED).tone(LabelTone::Danger).wraps().mx_4().mt_2()),
                    )
                    .children(
                        self.error.clone().map(|error| label(error).tone(LabelTone::Danger).wraps().mx_4().mt_2()),
                    )
                    .children(self.wants_text(cx).then(|| label(WANTS_TEXT).secondary().wraps().mx_4().mt_2()))
                    .children(notice)
                    .children(files)
                    .child(
                        div().px_4().py_2().child(
                            composer(FIELD, &draft)
                                .placeholder(if self.recipients.is_empty() { "Add someone first" } else { "iMessage" })
                                .disabled(self.busy)
                                .without_attach()
                                .when(!ready, |composer| composer.send_fill(theme.text.tertiary))
                                .on_event(cx.listener(|this, e: &ComposerEvent, _, cx| this.event(e, cx))),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::{Duration, Instant};

    use messages_core::bluebubbles::{BlueBubblesOptions, BlueBubblesTransport};
    use messages_core::cache::StateCache;
    use messages_core::testing::{Response, Server, serve};
    use messages_core::{MessagesStore, StoreOptions};
    use nd::system::SystemEvent;
    use serde_json::json;

    use super::*;

    const ONE: &str = "+15555550123";

    /// The demo with a new message on screen, and two files that were dropped and opened.
    struct Fixture {
        app: nd::test::TestApp,
        store: messages_core::MessagesStore,
        root: Entity<Root>,
        new_chat: Entity<NewChat>,
        dropped: nd::system::SystemEvent,
    }

    impl Fixture {
        fn new(dir: &std::path::Path) -> Self {
            let config = messages_core::config::Config { demo: true, ..Default::default() };
            let store = {
                let _guard = crate::rt::handle().enter();
                crate::root::build_store(&config, crate::rt::handle(), None).unwrap()
            };
            crate::rt::handle().block_on(store.start());
            let mut fixture = Self::over(dir, store);
            let files = ["dropped.txt", "opened.txt"].map(|name| dir.join(name));
            files.iter().for_each(|file| std::fs::write(file, "text").unwrap());
            let dropped = fixture.dropped.clone();
            crate::notify::event(&dropped, &mut fixture.app);
            crate::notify::event(&SystemEvent::OpenFiles(vec![files[1].clone()]), &mut fixture.app);
            fixture
        }

        /// New Message as it opens on `store`.
        fn over(dir: &std::path::Path, store: messages_core::MessagesStore) -> Self {
            use messages_core::config::Config;
            use nd::theme::{Preset, ThemeRegistry, ThemeState};
            let mut app = nd::test::TestApp::new();
            app.set_global(ThemeState(ThemeRegistry::new(Preset::Adwaita)));
            bridge::Bridge::install(&mut app);
            let config = Config { demo: true, ..Config::default() };
            let shared = store.clone();
            let window = app.open_window(nd::test::Size { width: 800., height: 600. }, |window, cx| {
                cx.new(|cx| Root::with_store(config, shared, window, cx))
            });
            let root = window.root().clone();
            root.update(&mut app, |root, cx| root.start_new_chat(cx));
            let new_chat = root.read(&app).new_chat.clone().unwrap();
            let paths = vec![dir.join("dropped.txt")];
            let dropped = SystemEvent::FileDrop { window: window.id(), paths, position: None };
            Self { app, store, root, new_chat, dropped }
        }

        fn with<R>(&mut self, act: impl FnOnce(&mut NewChat, &mut Context<NewChat>) -> R) -> R {
            let done = self.new_chat.clone().update(&mut self.app, act);
            self.app.flush_effects();
            done
        }

        fn write_and_send(&mut self) {
            self.with(|this, cx| {
                this.add(ONE.into(), None, cx);
                this.event(&ComposerEvent::Edited("hello".into()), cx);
                this.event(&ComposerEvent::Send, cx);
                assert!(this.busy);
            });
        }

        /// `why` the server started nothing, which may be that it said nothing.
        fn answer(&mut self, why: &str) {
            let shown = self.new_chat.clone();
            self.with(|this, cx| {
                let asked = this.unconfirmed || why == SEND_UNCONFIRMED;
                let message = NewMessage { asked, ..this.message(cx) };
                this.answered(&shown, Err(NotStarted { message, why: why.to_owned() }), cx)
            });
        }

        /// The recipients, the text and the number of files.
        fn written(&self) -> (Vec<String>, String, usize) {
            let this = self.new_chat.read(&self.app);
            let draft = &this.composer.read(&self.app).draft;
            (
                this.recipients.iter().map(|r| r.address.clone()).collect(),
                draft.text.to_string(),
                draft.attachments.len(),
            )
        }

        fn wait_for_the_conversation(&mut self) {
            self.wait("the conversation", |fixture| fixture.root.read(&fixture.app).unstarted.is_none());
        }

        fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
            let start = Instant::now();
            while !done(self) {
                assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
                nd::system::run_pending(&mut self.app);
                self.app.flush_effects();
            }
        }

        fn busy(&self) -> bool {
            self.new_chat.read(&self.app).busy
        }

        /// How often each file and the text is there, and in which conversations.
        fn sent(&self) -> ([usize; 3], std::collections::BTreeSet<String>) {
            let state = self.store.state();
            let rows = || state.messages.values().flatten().filter(|row| row.from_me);
            let file = |name: &str| rows().filter(|row| row.attachments.iter().any(|a| a.name == name)).count();
            let ours = |row: &&std::sync::Arc<messages_core::Message>| {
                row.text == "hello" || row.attachments.iter().any(|a| ["dropped.txt", "opened.txt"].contains(&&*a.name))
            };
            let chats = rows().filter(ours).map(|row| row.chat_guid.clone()).collect();
            ([file("dropped.txt"), file("opened.txt"), rows().filter(|row| row.text == "hello").count()], chats)
        }
    }

    fn alone(name: &str) -> Option<std::path::PathBuf> {
        crate::composer::tests::alone_in("new_chat", name)
    }

    #[test]
    fn a_new_conversation_takes_files_and_sends_them_once() {
        let Some(dir) = alone("a_new_conversation_takes_files_and_sends_them_once") else { return };
        let mut fixture = Fixture::new(&dir);
        assert_eq!(fixture.written().2, 2);
        // Files alone cannot start one.
        fixture.with(|this, cx| {
            this.add(ONE.into(), None, cx);
            assert!(this.wants_text(cx) && !this.ready(cx));
            this.event(&ComposerEvent::Send, cx);
            assert!(!this.busy);
        });
        fixture.write_and_send();
        // Clicked twice, and what is on its way stays as it was written.
        let dropped = fixture.dropped.clone();
        fixture.with(|this, cx| {
            this.event(&ComposerEvent::Send, cx);
            this.event(&ComposerEvent::Edited("other".into()), cx);
            this.query = "+15555550125".into();
            this.commit_query(cx);
        });
        crate::notify::event(&dropped, &mut fixture.app);
        assert_eq!(fixture.written(), (vec![ONE.to_owned()], "hello".to_owned(), 2));
        fixture.wait_for_the_conversation();
        assert!(fixture.root.read(&fixture.app).new_chat.is_none());
        let selected = fixture.store.state().selected_chat.clone().unwrap();
        assert_eq!(fixture.sent(), ([1, 1, 1], [selected].into()));
        assert!(!fixture.store.state().drafts.contains_key("new"), "the store has a draft of no conversation");
    }

    #[test]
    fn a_message_that_is_left_while_it_waits_goes_to_its_own_conversation() {
        let Some(dir) = alone("a_message_that_is_left_while_it_waits_goes_to_its_own_conversation") else { return };
        let mut fixture = Fixture::new(&dir);
        fixture.write_and_send();
        let (root, shown) = (fixture.root.clone(), fixture.new_chat.clone());
        root.update(&mut fixture.app, |root, cx| root.close_new_chat(cx));
        let elsewhere = fixture.store.state().selected_chat.clone();
        // New Message shows the one that waits, with nothing to click.
        root.update(&mut fixture.app, |root, cx| {
            root.start_new_chat(cx);
            assert!(root.new_chat.as_ref() == Some(&shown));
            root.close_new_chat(cx);
        });
        fixture.wait_for_the_conversation();
        let (count, chats) = fixture.sent();
        assert_eq!((count, chats.len()), ([1, 1, 1], 1));
        assert!(!chats.contains(&elsewhere.unwrap_or_default()));
        root.update(&mut fixture.app, |root, cx| {
            root.start_new_chat(cx);
            assert!(root.new_chat.as_ref() != Some(&shown), "a message that went is shown as new");
        });
    }

    #[test]
    fn a_message_that_did_not_start_a_conversation_stays_as_it_was_written() {
        let name = "a_message_that_did_not_start_a_conversation_stays_as_it_was_written";
        let Some(dir) = alone(name) else { return };
        let mut fixture = Fixture::new(&dir);
        let (root, shown) = (fixture.root.clone(), fixture.new_chat.clone());
        let all = (vec![ONE.to_owned()], "hello".to_owned(), 2);
        fixture.with(|this, cx| {
            this.add(ONE.into(), None, cx);
            this.event(&ComposerEvent::Edited("hello".into()), cx);
        });
        // As `send` leaves it, on a server that does not answer.
        let waits = |fixture: &mut Fixture| {
            fixture.with(|this, _| (this.busy, this.error) = (true, None));
            root.update(&mut fixture.app, |root, _| root.unstarted = Some(shown.clone()));
        };
        let told = |fixture: &Fixture| {
            let this = fixture.new_chat.read(&fixture.app);
            (this.unconfirmed, this.error.clone(), this.ready(&fixture.app))
        };

        waits(&mut fixture);
        fixture.answer("Not sent: no");
        assert_eq!((fixture.written(), told(&fixture)), (all.clone(), (false, Some("Not sent: no".into()), true)));

        // Lost while another conversation is open, which says where the message is.
        waits(&mut fixture);
        root.update(&mut fixture.app, |root, cx| root.close_new_chat(cx));
        fixture.answer(SEND_UNCONFIRMED);
        let error = fixture.store.state().error.clone().unwrap();
        assert!(error.contains("New Message"), "{error}");
        root.update(&mut fixture.app, |root, cx| root.start_new_chat(cx));
        assert!(root.read(&fixture.app).new_chat.as_ref() == Some(&shown));
        assert_eq!((fixture.written(), told(&fixture)), (all.clone(), (true, None, true)));

        // A refusal says nothing about the try whose answer was lost.
        waits(&mut fixture);
        fixture.answer("Not sent: no");
        assert_eq!((fixture.written(), told(&fixture)), (all, (true, Some("Not sent: no".into()), true)));
        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(5));
            nd::system::run_pending(&mut fixture.app);
        }
        assert_eq!(fixture.sent().0, [0, 0, 0], "sent without a click");

        root.update(&mut fixture.app, |root, cx| {
            root.cancel_new_chat(cx);
            root.start_new_chat(cx);
            assert!(root.new_chat.as_ref() != Some(&shown));
        });
    }

    #[test]
    fn what_is_on_its_way_cannot_be_cancelled_and_ends_only_itself() {
        let Some(dir) = alone("what_is_on_its_way_cannot_be_cancelled_and_ends_only_itself") else { return };
        let mut fixture = Fixture::new(&dir);
        let (root, shown) = (fixture.root.clone(), fixture.new_chat.clone());
        messages_core::demo::STARTS.held.store(true, SeqCst);
        fixture.write_and_send();
        let other = root.update(&mut fixture.app, |root, cx| {
            root.cancel_new_chat(cx);
            assert!(root.new_chat.as_ref() == Some(&shown) && root.unstarted.as_ref() == Some(&shown));
            // Another one on screen, however it got there.
            let weak = cx.weak_entity();
            let other = cx.new(|cx| NewChat::new(weak, cx));
            root.new_chat = Some(other.clone());
            other
        });
        messages_core::demo::STARTS.held.store(false, SeqCst);
        fixture.wait_for_the_conversation();
        assert!(root.read(&fixture.app).new_chat.as_ref() == Some(&other));
    }

    /// A server on localhost, which answers the nth message that starts a conversation once `released` is n.
    struct Http {
        server: Server,
        cache: PathBuf,
        created: Arc<AtomicUsize>,
        released: Arc<AtomicUsize>,
    }

    impl Http {
        /// `answers` one after the other, and then with a conversation.
        fn new(dir: &std::path::Path, answers: &'static [fn() -> Response]) -> Self {
            let (created, released): (Arc<AtomicUsize>, Arc<AtomicUsize>) = Default::default();
            let (calls, free) = (created.clone(), released.clone());
            let ok = |data| Response::json(200, json!({ "status": 200, "data": data, "metadata": { "total": 1 } }));
            let info = json!({
                "computer_id": "mac", "server_version": "1", "detected_icloud": "me", "private_api": true,
                "helper_connected": true, "os_version": "15.6",
            });
            let first = json!([{ "originalROWID": 1, "guid": "first", "dateCreated": 1, "isFromMe": false }]);
            let uploads = AtomicUsize::new(0);
            let server = crate::rt::handle().block_on(serve(move |request| match request.path() {
                "/api/v1/server/info" => ok(info.clone()),
                "/api/v1/message/query" => ok(first.clone()),
                "/api/v1/chat/new" => {
                    let call = calls.fetch_add(1, SeqCst);
                    let start = Instant::now();
                    while free.load(SeqCst) <= call && start.elapsed() < Duration::from_secs(20) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    let started = || ok(json!({ "guid": "existing", "chatIdentifier": "existing", "style": 43 }));
                    answers.get(call).map_or_else(started, |answer| answer())
                }
                "/api/v1/message/attachment" => {
                    let n = uploads.fetch_add(1, SeqCst);
                    let chats = json!([{ "guid": "existing" }]);
                    ok(json!({ "guid": format!("upload-{n}"), "dateCreated": 2000 + n, "isFromMe": true, "chats": chats }))
                }
                _ => Response::json(404, json!({ "status": 404, "message": "Not Found" })),
            }));
            Self { server, cache: dir.join("cache"), created, released }
        }

        fn store(&self) -> MessagesStore {
            let options = BlueBubblesOptions {
                url: self.server.url.clone(),
                password: "p".into(),
                attachments_dir: self.cache.join("attachments"),
            };
            let cache = Some(Arc::new(StateCache::new(&self.cache)));
            let store = MessagesStore::new(
                Arc::new(BlueBubblesTransport::new(options, Default::default())),
                StoreOptions { cache, ..StoreOptions::default() },
                crate::rt::handle(),
            );
            crate::rt::handle().block_on(store.start_without_socket(&["elsewhere", "existing"]));
            store
        }

        /// New Message with two files in it.
        fn fixture(&self, dir: &std::path::Path) -> Fixture {
            let mut fixture = Fixture::over(dir, self.store());
            let files = ["dropped.txt", "opened.txt"].map(|name| dir.join(name));
            files.iter().for_each(|file| std::fs::write(file, "chosen").unwrap());
            fixture.with(|this, cx| this.attach_files(files.to_vec(), cx));
            fixture
        }

        fn send(&self, fixture: &mut Fixture, create: usize) {
            fixture.with(|this, cx| this.event(&ComposerEvent::Send, cx));
            let created = self.created.clone();
            fixture.wait("the request", move |_| created.load(SeqCst) == create);
        }

        fn uploads(&self) -> Vec<String> {
            let requests = self.server.requests.lock();
            let uploads = requests.iter().filter(|request| request.path() == "/api/v1/message/attachment");
            uploads.map(|request| String::from_utf8_lossy(&request.body).into_owned()).collect()
        }
    }

    #[test]
    fn a_file_that_is_replaced_after_the_click_goes_as_it_was() {
        let Some(dir) = alone("a_file_that_is_replaced_after_the_click_goes_as_it_was") else { return };
        let http = Http::new(&dir, &[]);
        let mut fixture = http.fixture(&dir);
        fixture.write_and_send();
        http.send(&mut fixture, 1);
        std::fs::write(dir.join("dropped.txt"), "replaced").unwrap();
        std::fs::remove_file(dir.join("opened.txt")).unwrap();
        http.released.store(1, SeqCst);
        fixture.wait_for_the_conversation();
        fixture.wait("the files", |fixture| fixture.store.pending_sends() == 0);
        let uploads = http.uploads();
        assert_eq!(uploads.len(), 2);
        assert!(uploads.iter().all(|body| body.contains("chosen") && body.contains("existing")));
        assert!(uploads[0].contains("dropped.txt") && uploads[1].contains("opened.txt"));
        assert_eq!(fixture.store.unsent_message(), None);
        crate::rt::handle().block_on(fixture.store.stop());
    }

    #[test]
    fn a_lost_answer_and_a_refusal_leave_what_the_next_click_sends() {
        let Some(dir) = alone("a_lost_answer_and_a_refusal_leave_what_the_next_click_sends") else { return };
        let refused = || Response::json(400, json!({ "status": 400, "message": "refused" }));
        let http = Http::new(&dir, Box::leak(Box::new([Response::lost as fn() -> Response, refused])));
        let mut fixture = http.fixture(&dir);
        let all = (vec![ONE.to_owned()], "hello".to_owned(), 2);
        fixture.write_and_send();
        http.send(&mut fixture, 1);
        for (create, refused) in [(1, false), (2, true)] {
            if refused {
                http.send(&mut fixture, create);
            }
            http.released.store(create, SeqCst);
            fixture.wait("the end of it", |fixture| !fixture.busy());
            let this = fixture.new_chat.read(&fixture.app);
            assert_eq!((this.unconfirmed, this.error.is_some(), this.cancel_label()), (true, refused, "Discard"));
            assert_eq!((fixture.written(), http.uploads().len()), (all.clone(), 0));
        }
        fixture.with(|this, cx| {
            let first = this.composer.read(cx).draft.attachments[0].id.clone();
            this.event(&ComposerEvent::Remove(first), cx);
            this.event(&ComposerEvent::Edited("again".into()), cx);
        });
        // Only copies are left to send, and what was changed is on disk.
        ["dropped.txt", "opened.txt"].iter().for_each(|name| std::fs::remove_file(dir.join(name)).unwrap());
        fixture.wait("the change on disk", |fixture| {
            fixture.store.unsent_message().is_some_and(|kept| kept.text == "again" && kept.files.len() == 1)
        });
        http.released.store(3, SeqCst);
        http.send(&mut fixture, 3);
        fixture.wait_for_the_conversation();
        fixture.wait("the file", |fixture| fixture.store.pending_sends() == 0);
        let uploads = http.uploads();
        assert!(uploads.len() == 1 && uploads[0].contains("opened.txt") && uploads[0].contains("chosen"));
        crate::rt::handle().block_on(fixture.store.stop());
    }

    /// Quit with the request at the server, and what the next launch has in New Message.
    #[test]
    fn a_quit_leaves_the_message_for_the_next_launch() {
        let Some(dir) = alone("a_quit_leaves_the_message_for_the_next_launch") else { return };
        let http = Http::new(&dir, &[]);
        let mut fixture = http.fixture(&dir);
        fixture.write_and_send();
        http.send(&mut fixture, 1);
        let store = fixture.store.clone();
        let stopping = crate::rt::handle().spawn(async move { store.stop().await });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!stopping.is_finished(), "it does not wait for the answer");
        http.released.store(1, SeqCst);
        crate::rt::handle().block_on(stopping).unwrap();
        drop(fixture);

        let mut fixture = Fixture::over(&dir, http.store());
        assert_eq!(fixture.written(), (vec![ONE.to_owned()], "hello".to_owned(), 2));
        assert!(fixture.new_chat.read(&fixture.app).unconfirmed && !fixture.busy());
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(5));
            nd::system::run_pending(&mut fixture.app);
        }
        assert_eq!((http.created.load(SeqCst), http.uploads().len()), (1, 0), "sent without a click");
        let root = fixture.root.clone();
        root.update(&mut fixture.app, |root, cx| root.cancel_new_chat(cx));
        crate::rt::handle().block_on(fixture.store.stop());
        assert_eq!(Fixture::over(&dir, http.store()).written(), (Vec::new(), String::new(), 0));
        assert!(std::fs::read_dir(http.cache.join("new-message")).unwrap().next().is_none());
    }

    #[test]
    fn addresses_are_phone_numbers_or_emails() {
        assert!(is_address("+1 (555) 010-2000"));
        assert!(is_address("someone@example.com"));
        assert!(!is_address("12345"));
        assert!(!is_address("someone@example"));
        assert_eq!(normalize(" +1 (555) 010-2000 "), "+15550102000");
        assert_eq!(normalize(" Someone@Example.com "), "someone@example.com");
    }
}
