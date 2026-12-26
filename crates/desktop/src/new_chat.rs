//! A new conversation: recipients in a To: row, suggestions from contacts and existing
//! one-to-one chats, the first message, send. Shown in place of the conversation; Escape or a
//! successful send closes it.

use messages_core::format::format_address;
use messages_core::store::{SEND_UNCONFIRMED, Session};
use nd::prelude::*;

use crate::bridge;
use crate::composer::{Carried, Composer, UNDER_FILES, file_chip, files_area, problem_line};
use crate::root::{Root, with_root};

const UNCONFIRMED: &str = "The text may already have been sent. Check the conversation before you send it again.";
const WANTS_TEXT: &str = "Write a message first. It starts the conversation, and the files are attached there.";
const FILES_LATER: &str = "The files are attached to the conversation once it starts. You send them from there.";
const MOVED: &str = "The account or the server has changed since.";
const NAMELESS: &str = "The Mac does not say which Apple Account it uses now.";
const FIELD: &str = "new-chat-composer";

/// Why what was written for a session that is over has not been sent.
pub fn moved(cx: &App) -> String {
    let nameless = bridge::store(cx).is_some_and(|store| store.nameless().is_some());
    if nameless { NAMELESS } else { MOVED }.to_owned()
}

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

#[derive(Clone)]
pub struct Recipient {
    address: String,
    name: Option<String>,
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
    /// It was sent once, so leaving it does not throw it away.
    tried: bool,
    /// The conversation did not take all of the files.
    left: bool,
    /// See [`Composer::set_problem`].
    problem: Option<SharedString>,
    /// How many other new messages wait with files that came back.
    others: usize,
}

impl NewChat {
    pub fn new(root: WeakEntity<Root>, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(Composer::for_new_chat);
        let watch = cx.observe(&composer, |_, _, cx| cx.notify());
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
            tried: false,
            left: false,
            problem: None,
            others: 0,
        }
    }

    pub fn cancel_label(&self) -> &'static str {
        if self.tried && !self.busy { "Discard" } else { "Cancel" }
    }

    /// While the message is being sent the recipients are those it goes to.
    fn add(&mut self, address: String, name: Option<String>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if !self.recipients.iter().any(|r| r.address == address) {
            self.recipients.push(Recipient { address, name });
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
        let addresses = self.recipients.iter().map(|r| r.address.clone()).collect();
        let text = self.composer.read(cx).draft.text.trim().to_owned();
        (self.busy, self.tried, self.left) = (true, true, false);
        self.error = None;
        cx.notify();
        if let Some(root) = self.root.upgrade() {
            let this = this.clone();
            root.update(cx, |root, cx| {
                root.unstarted = Some(this);
                cx.notify();
            });
        }
        let session = store.session();
        crate::rt::spawn(store.create_chat(addresses, text), move |started, cx| {
            let shown = this.clone();
            this.update(cx, |this, cx| this.answered(&shown, started, session, cx));
        });
    }

    /// The files that waited in a conversation of another account or server, for the people in it.
    pub fn recovered(root: WeakEntity<Root>, to: Vec<Recipient>, files: Vec<Carried>, cx: &mut Context<Self>) -> Self {
        let mut this = Self::new(root, cx);
        this.composer.update(cx, |composer, cx| composer.put_back(files, cx));
        this.recipients = to;
        this.tried = true;
        this.error = Some(format!("{} The files have not been sent.", moved(cx)));
        this
    }

    pub fn is_empty(&self, cx: &App) -> bool {
        let draft = &self.composer.read(cx).draft;
        self.recipients.is_empty() && self.query.is_empty() && draft.text.is_empty() && draft.attachments.is_empty()
    }

    pub fn has_files(&self, cx: &App) -> bool {
        !self.composer.read(cx).draft.attachments.is_empty()
    }

    pub fn set_around(&mut self, problem: Option<SharedString>, others: usize, cx: &mut Context<Self>) {
        if self.problem != problem || self.others != others {
            (self.problem, self.others) = (problem, others);
            cx.notify();
        }
    }

    /// The conversation started and gets the files, unsent, or everything stays as it was written
    /// for another try.
    fn answered(
        &mut self,
        this: &Entity<Self>,
        started: Result<String, String>,
        session: Session,
        cx: &mut Context<Self>,
    ) {
        self.busy = false;
        cx.notify();
        let Some(root) = self.root.upgrade() else { return };
        // The store looked before it answered, which can be a while ago.
        let here = bridge::store(cx).is_some_and(|store| store.is_in(&session));
        let started = started.and_then(|chat| if here { Ok(chat) } else { Err(SEND_UNCONFIRMED.to_owned()) });
        let not = match started {
            Ok(chat) => {
                self.unconfirmed = false;
                let files = self.composer.update(cx, |composer, _| {
                    composer.draft.text = SharedString::default();
                    composer.take_files()
                });
                let to = self.recipients.clone();
                let left = if files.is_empty() {
                    files
                } else {
                    root.update(cx, |root, cx| root.hand_over(&chat, to, session, files, cx))
                };
                if left.is_empty() {
                    root.update(cx, |root, cx| root.finish_new_chat(this, cx));
                    return;
                }
                self.left = true;
                self.composer.update(cx, |composer, cx| composer.put_back(left, cx));
                self.files_left(cx)
            }
            Err(why) => {
                tracing::warn!("new chat: {}", messages_core::private::scrub(&why));
                self.unconfirmed |= why == SEND_UNCONFIRMED;
                self.error = match &*why {
                    SEND_UNCONFIRMED => (!here).then(|| moved(cx)),
                    _ => Some(why.clone()),
                };
                Some(format!("{}. The message is in New Message.", why.trim_end_matches('.')))
            }
        };
        root.update(cx, |root, cx| {
            cx.notify();
            if let Some(not) = not.filter(|_| root.new_chat.as_ref() != Some(this)) {
                root.report(not, cx);
            }
        });
    }

    fn files_left(&self, cx: &App) -> Option<String> {
        let count = self.composer.read(cx).draft.attachments.len();
        let files = if count == 1 { "1 file is".to_owned() } else { format!("{count} files are") };
        (self.left && count > 0)
            .then(|| format!("The conversation has started and takes no more files. {files} still in New Message."))
    }

    fn files(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let unsaved = self.composer.update(cx, |composer, cx| composer.unsaved_chips(FIELD, cx));
        let ready = self.composer.read(cx).draft.attachments.clone().into_iter().filter(|file| file.path.is_some());
        let chips = ready.map(|file| {
            let id = file.id.clone();
            let remove = cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.event(&ComposerEvent::Remove(id.clone()), cx);
            });
            file_chip(FIELD, file, self.busy, remove)
        });
        let chips: Vec<AnyElement> = chips.chain(unsaved).collect();
        if chips.is_empty() {
            return None;
        }
        let later = if self.wants_text(cx) { WANTS_TEXT } else { FILES_LATER };
        let later = v_flex()
            .min_h(px(UNDER_FILES))
            .justify_center()
            .child(label(later).id("new-chat-files-later").secondary().wraps());
        let files = v_flex().px_4().pb_2().gap_2().child(files_area(FIELD, chips)).child(later);
        Some(files.into_any_element())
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
        let waiting = (self.others > 0).then(|| {
            let line = match self.others {
                1 => "Another new message is waiting with its files.".to_owned(),
                others => format!("{others} other new messages are waiting with their files."),
            };
            h_flex()
                .px_4()
                .py_2()
                .gap_2()
                .items_center()
                .child(v_flex().flex_1().min_w_0().child(label(line).wraps()))
                .child(button("new-chat-waiting", "Show").focusable().disabled(self.busy).on_click(
                    // No listener of this view: the window reads it.
                    |_: &ClickEvent, _, cx| with_root(cx, |root, cx| root.show_waiting(cx)),
                ))
        });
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
                        .child(
                            button("new-chat-cancel", self.cancel_label())
                                .disabled(self.busy)
                                .on_click(|_: &ClickEvent, _, cx| with_root(cx, |root, cx| root.cancel_new_chat(cx))),
                        ),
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
            .children(waiting)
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
                    .children(self.problem.clone().map(problem_line))
                    .children(
                        self.unconfirmed.then(|| label(UNCONFIRMED).tone(LabelTone::Danger).wraps().mx_4().mt_2()),
                    )
                    .children(
                        self.error.clone().map(|error| label(error).tone(LabelTone::Danger).wraps().mx_4().mt_2()),
                    )
                    .children(self.files_left(cx).map(|left| label(left).wraps().mx_4().mt_2()))
                    .children(notice)
                    .child(
                        div().px_4().py_2().child(
                            composer(FIELD, &draft)
                                .placeholder(if self.recipients.is_empty() { "Add someone first" } else { "iMessage" })
                                .disabled(self.busy)
                                .without_attach()
                                .when(!ready, |composer| composer.send_fill(theme.text.tertiary))
                                .on_event(cx.listener(|this, e: &ComposerEvent, _, cx| this.event(e, cx))),
                        ),
                    )
                    .children(files),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use messages_core::cache::StateCache;
    use messages_core::config::Config;
    use messages_core::petrel::{PetrelOptions, PetrelTransport, Server};
    use messages_core::{MessagesStore, StoreOptions};
    use nd::components::forms::PastedImage;
    use nd::system::SystemEvent;
    use nd::theme::{Preset, ThemeRegistry, ThemeState};
    use nd_ui::WindowId;
    use petrel_proto::{Reached, SendState};

    use super::*;
    use crate::bridge::Bridge;
    use crate::fake::{self, Petrel};

    const ONE: &str = "+15555550123";
    const ELSEWHERE: &str = "+15555550199";
    const ANOTHER: Option<&str> = Some("you@example.com");

    enum Answer {
        Started,
        Refused,
        Lost,
    }

    /// The app on a scripted server that has a conversation with `ELSEWHERE`, with New Message open.
    struct Fixture {
        app: nd::test::TestApp,
        dir: PathBuf,
        petrel: Petrel,
        store: MessagesStore,
        window: WindowId,
        root: Entity<Root>,
        new_chat: Entity<NewChat>,
    }

    fn store(petrel: &Petrel, dir: &Path) -> MessagesStore {
        let server = Server::new(&petrel.link, "").unwrap();
        let options = PetrelOptions { server, attachments_dir: dir.join("attachments") };
        let cache = Some(Arc::new(StateCache::new(&dir.join("cache"))));
        let store = MessagesStore::new(
            Arc::new(PetrelTransport::new(options).unwrap()),
            StoreOptions { cache, warm_chats: Some(0), reconcile_every_ms: Some(0), ..StoreOptions::default() },
            crate::rt::handle(),
        );
        crate::rt::handle().block_on(store.start());
        store
    }

    impl Fixture {
        fn new(dir: &Path, chats: &[&str]) -> Self {
            Self::sized(dir, chats, 800.)
        }

        fn sized(dir: &Path, chats: &[&str], width: f32) -> Self {
            let petrel = crate::rt::handle().block_on(Petrel::start());
            for (chat, date) in chats.iter().chain([&ELSEWHERE]).zip(1000..) {
                let mut world = petrel.world.lock();
                world.chats.push(fake::chat(chat));
                world.store(fake::message(&format!("first of {chat}"), chat, "hi", date));
            }
            let store = store(&petrel, dir);
            let mut app = nd::test::TestApp::new();
            app.set_global(ThemeState(ThemeRegistry::new(Preset::Adwaita)));
            Bridge::install(&mut app);
            let shared = store.clone();
            let window = app.open_window(nd::test::Size { width, height: 600. }, |window, cx| {
                cx.new(|cx| Root::with_store(Config::default(), shared, window, cx))
            });
            let (root, window) = (window.root().clone(), window.id());
            root.update(&mut app, |root, cx| root.start_new_chat(cx));
            let new_chat = root.read(&app).new_chat.clone().unwrap();
            let mut fixture = Self { app, dir: dir.to_owned(), petrel, store, window, root, new_chat };
            fixture.wait("the first conversation", |fixture| {
                fixture.store.state().selected_chat.as_deref() == Some(ELSEWHERE)
            });
            fixture
        }

        fn file(&self, name: &str) -> PathBuf {
            let file = self.dir.join(name);
            std::fs::write(&file, name).unwrap();
            file
        }

        fn files(&self, prefix: &str, count: usize) -> Vec<PathBuf> {
            (0..count).map(|n| self.file(&format!("{prefix}-{n}.txt"))).collect()
        }

        fn drop_files(&mut self, paths: Vec<PathBuf>) {
            let dropped = SystemEvent::FileDrop { window: self.window, paths, position: None };
            crate::notify::event(&dropped, &mut self.app);
            self.app.flush_effects();
        }

        fn with<R>(&mut self, act: impl FnOnce(&mut NewChat, &mut Context<NewChat>) -> R) -> R {
            let done = self.new_chat.clone().update(&mut self.app, act);
            self.app.flush_effects();
            done
        }

        fn root<R>(&mut self, act: impl FnOnce(&mut Root, &mut Context<Root>) -> R) -> R {
            let done = self.root.clone().update(&mut self.app, act);
            self.app.flush_effects();
            done
        }

        fn write(&mut self) {
            self.write_to(ONE);
        }

        fn write_to(&mut self, chat: &str) {
            self.with(|this, cx| {
                this.add(chat.into(), None, cx);
                this.event(&ComposerEvent::Edited("hello".into()), cx);
            });
        }

        /// Draws for as long as what just opened or came in is animated.
        fn draw(&mut self) {
            for _ in 0..30 {
                self.app.flush_effects();
                self.app.advance_clock(0.05);
                self.app.frame();
            }
        }

        fn there(&mut self, id: &str) -> bool {
            self.draw();
            nd::test::by_test_id(&mut self.app, self.window, id).is_some()
        }

        fn click(&mut self, id: &str) {
            assert!(self.there(id), "no {id}");
            nd::test::click(&mut self.app, self.window, id);
            self.app.flush_effects();
        }

        fn shows(&mut self, words: &str) -> bool {
            self.draw();
            nd::test::text(&mut self.app, self.window).contains(words)
        }

        /// Clicks Send, and waits for the server to have the text, whose answer it holds.
        fn send(&mut self) {
            self.petrel.world.lock().slow = true;
            let asked = self.creates();
            self.click("new-chat-composer.send");
            self.wait("the request", |fixture| fixture.creates() > asked);
        }

        fn creates(&self) -> usize {
            self.petrel.world.lock().count("POST chats")
        }

        fn answer(&self, answer: Answer) {
            let mut world = self.petrel.world.lock();
            world.slow = false;
            let held: Vec<_> =
                world.sends.values().filter(|send| matches!(send.state, SendState::Handed)).cloned().collect();
            for send in held {
                let state = match answer {
                    Answer::Started => {
                        let sent = fake::message(&send.id, &send.chat.clone().unwrap(), "hello", crate::ui::now_ms());
                        SendState::Sent {
                            message: Box::new(world.store(petrel_proto::Message { from_me: true, ..sent })),
                        }
                    }
                    Answer::Refused => SendState::Failed { reached: Reached::No, reason: "refused".into() },
                    Answer::Lost => SendState::Failed { reached: Reached::Unknown, reason: "lost".into() },
                };
                world.sends.get_mut(&send.id).unwrap().state = state;
            }
        }

        fn wait(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
            let start = Instant::now();
            while !done(self) {
                assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for {what}");
                self.pump();
            }
            self.pump();
        }

        fn pump(&mut self) {
            std::thread::sleep(Duration::from_millis(5));
            nd::system::run_pending(&mut self.app);
            self.app.flush_effects();
        }

        fn end(&mut self) {
            self.wait("the end of it", |fixture| !fixture.new_chat.read(&fixture.app).busy);
        }

        /// The recipients, the text and the names of the files in New Message.
        fn written(&self) -> (Vec<String>, String, Vec<String>) {
            let this = self.new_chat.read(&self.app);
            let draft = &this.composer.read(&self.app).draft;
            (this.recipients.iter().map(|r| r.address.clone()).collect(), draft.text.to_string(), names(draft))
        }

        fn conversation(&self) -> Entity<Composer> {
            self.root.read(&self.app).composer.clone()
        }

        /// The conversation that is open, and the names of the files in its composer.
        fn open(&mut self) -> (String, Vec<String>) {
            self.conversation().update(&mut self.app, |composer, cx| composer.sync(cx));
            let composer = self.conversation().read(&self.app);
            (self.store.state().selected_chat.clone().unwrap(), names(&composer.draft))
        }

        /// The files that wait in the open conversation.
        fn handed(&mut self) -> Vec<String> {
            self.conversation().update(&mut self.app, |composer, cx| composer.sync(cx));
            self.conversation().read(&self.app).handed_names(&self.app)
        }

        /// Every way a submission reaches the field of the conversation ends here: Return, a repeat
        /// of it, or an input method.
        fn submit(&mut self) {
            assert!(self.there("composer.field"));
            let field = nd::test::by_test_id(&mut self.app, self.window, "composer.field").unwrap();
            self.app.emit(field.id, TextSubmitted { text: field.value.clone().unwrap_or_default().into() });
            self.app.flush_effects();
        }

        fn type_there(&mut self, words: &str) {
            let typed = ComposerEvent::Edited(words.to_owned().into());
            self.conversation().update(&mut self.app, |composer, cx| composer.change(&typed, cx));
            self.app.flush_effects();
        }

        /// The files of the pictures that were pasted here.
        fn pictures(&self) -> Vec<PathBuf> {
            let files = self.new_chat.read(&self.app).composer.read(&self.app).draft.attachments.iter();
            files.map(|file| file.path.clone().unwrap()).collect()
        }

        fn paste(&mut self) {
            let picture = PastedImage { bytes: Arc::from(&b"pixels"[..]), mime: "image/png".into() };
            self.with(|this, cx| this.event(&ComposerEvent::Images(vec![picture]), cx));
            self.wait("the picture", |fixture| {
                fixture.new_chat.read(&fixture.app).composer.read(&fixture.app).all_saved()
            });
        }

        fn new_message(&mut self) {
            self.root(|root, cx| root.start_new_chat(cx));
            self.new_chat = self.root.read(&self.app).new_chat.clone().unwrap();
            // The one before goes with the test's handle to it.
            self.app.flush_effects();
        }

        /// The store has its answer, and the window does not know yet.
        fn answered_behind_the_window(&self) {
            self.answer(Answer::Started);
            let start = Instant::now();
            while self.store.state().selected_chat.as_deref() != Some(ONE) {
                assert!(start.elapsed() < Duration::from_secs(30));
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(200));
            assert!(self.new_chat.read(&self.app).busy);
        }

        fn select(&mut self, chat: &str) {
            crate::rt::handle().block_on(self.store.select_chat(Some(chat)));
            self.pump();
            self.conversation().update(&mut self.app, |composer, cx| composer.sync(cx));
        }

        fn uploads(&self) -> usize {
            self.petrel.world.lock().uploads.len()
        }

        /// Long enough for a file to go by itself.
        fn nothing_goes(&mut self) {
            for _ in 0..60 {
                self.pump();
            }
            assert_eq!((self.uploads(), self.store.pending_sends()), (0, 0), "sent without a click");
        }

        fn name_account(&mut self, account: Option<&str>) {
            {
                let mut world = self.petrel.world.lock();
                world.info.account = account.map(str::to_owned);
                world.hang_up();
            }
            // Without the window, which may have an answer waiting.
            let start = Instant::now();
            while self.store.state().server.as_ref().and_then(|server| server.icloud_account.as_deref()) != account {
                assert!(start.elapsed() < Duration::from_secs(30));
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn names(draft: &Draft) -> Vec<String> {
        draft.attachments.iter().map(|file| file.name.to_string()).collect()
    }

    fn alone(name: &str) -> Option<PathBuf> {
        crate::composer::tests::alone_in("new_chat", name)
    }

    #[test]
    fn the_files_wait_in_the_conversation_for_a_click_there() {
        let Some(dir) = alone("the_files_wait_in_the_conversation_for_a_click_there") else { return };
        let mut fixture = Fixture::new(&dir, &[]);
        let (dropped, opened) = (fixture.file("dropped.txt"), fixture.file("opened.txt"));
        fixture.drop_files(vec![dropped]);
        crate::notify::event(&SystemEvent::OpenFiles(vec![opened]), &mut fixture.app);
        let picture = PastedImage { bytes: Arc::from(&b"pixels"[..]), mime: "image/png".into() };
        fixture.with(|this, cx| this.event(&ComposerEvent::Images(vec![picture]), cx));
        let all: Vec<String> = ["dropped.txt", "opened.txt", "Pasted image.png"].map(str::to_owned).into();
        assert_eq!(fixture.written().2, all);
        fixture
            .wait("the picture", |fixture| fixture.new_chat.read(&fixture.app).composer.read(&fixture.app).all_saved());

        // Files alone start nothing.
        fixture.with(|this, cx| {
            this.add(ONE.into(), None, cx);
            this.event(&ComposerEvent::Send, cx);
            assert!(!this.busy);
        });
        assert!(!fixture.there("new-chat-composer.send") && fixture.shows(WANTS_TEXT));
        fixture.write();
        assert!(fixture.shows(FILES_LATER));

        fixture.send();
        // Sent once, and as it was written.
        let late = fixture.file("late.txt");
        fixture.drop_files(vec![late]);
        fixture.with(|this, cx| {
            this.event(&ComposerEvent::Send, cx);
            this.event(&ComposerEvent::Edited("other".into()), cx);
            this.query = "+15555550125".into();
            this.commit_query(cx);
        });
        assert_eq!(fixture.written(), (vec![ONE.to_owned()], "hello".to_owned(), all.clone()));
        fixture.answer(Answer::Started);
        fixture.wait("the conversation", |fixture| fixture.root.read(&fixture.app).new_chat.is_none());
        assert_eq!((fixture.open(), fixture.handed()), ((ONE.to_owned(), Vec::new()), all.clone()));
        assert!(fixture.root.read(&fixture.app).unstarted.is_none());
        // Return, held or late or from an input method, and Send are for what is typed there.
        for _ in 0..2 {
            fixture.submit();
        }
        assert!(!fixture.there("composer.send"));
        fixture.nothing_goes();
        let own = fixture.file("own.txt");
        fixture.drop_files(vec![own]);
        fixture.type_there("typed there");
        assert_eq!(fixture.open().1, ["own.txt"]);
        fixture.click("composer.send");
        fixture.wait("the text", |fixture| fixture.store.pending_sends() == 0 && fixture.uploads() == 1);
        assert_eq!((fixture.open().1, fixture.handed()), (Vec::new(), all));
        assert_eq!(fixture.creates(), 1);

        assert!(fixture.shows("3 files from New Message"));
        fixture.click("composer.handed.send");
        fixture.wait("the files", |fixture| fixture.uploads() == 4 && fixture.store.pending_sends() == 0);
        assert!(fixture.handed().is_empty() && !fixture.there("composer.handed"));
        let mut sent: Vec<_> = fixture.petrel.world.lock().uploads.values().cloned().collect();
        sent.sort();
        assert_eq!(sent, [&b"dropped.txt"[..], b"opened.txt", b"own.txt", b"pixels"]);
        let world = fixture.petrel.world.lock();
        assert_eq!(world.count(&format!("POST chats/{ONE}/messages")), 5);
    }

    #[test]
    fn the_files_of_a_message_that_was_left_go_to_its_own_conversation() {
        let Some(dir) = alone("the_files_of_a_message_that_was_left_go_to_its_own_conversation") else { return };
        let mut fixture = Fixture::new(&dir, &[]);
        let (ours, theirs) = (fixture.files("ours", 2), fixture.files("theirs", 1));
        fixture.drop_files(ours);
        fixture.write();
        fixture.send();
        let shown = fixture.new_chat.clone();
        fixture.root(|root, cx| root.close_new_chat(cx));
        // New Message shows the one that waits.
        fixture.root(|root, cx| {
            root.start_new_chat(cx);
            assert!(root.new_chat.as_ref() == Some(&shown));
            root.close_new_chat(cx);
        });
        fixture.drop_files(theirs);
        assert_eq!(fixture.open(), (ELSEWHERE.to_owned(), vec!["theirs-0.txt".to_owned()]));

        fixture.answer(Answer::Started);
        fixture.wait("the conversation", |fixture| fixture.root.read(&fixture.app).unstarted.is_none());
        assert_eq!((fixture.open().1, fixture.handed()), (Vec::new(), vec!["ours-0.txt".into(), "ours-1.txt".into()]));
        fixture.select(ELSEWHERE);
        assert_eq!((fixture.open().1, fixture.handed()), (vec!["theirs-0.txt".into()], Vec::new()));
        fixture.nothing_goes();
        fixture.root(|root, cx| {
            root.start_new_chat(cx);
            assert!(root.new_chat.as_ref() != Some(&shown), "a message that went is shown as new");
        });
    }

    #[test]
    fn files_that_the_conversation_has_no_room_for_stay() {
        let Some(dir) = alone("files_that_the_conversation_has_no_room_for_stay") else { return };
        let mut fixture = Fixture::new(&dir, &[ONE]);
        for leaves in [false, true] {
            fixture.root(|root, cx| root.close_new_chat(cx));
            fixture.select(ONE);
            let own = fixture.files("own", 100);
            fixture.drop_files(own);
            for (name, count) in [("there", 99), ("ours", 3)] {
                fixture.new_message();
                let files = fixture.files(name, count);
                fixture.drop_files(files);
                fixture.write();
                fixture.send();
                if leaves {
                    fixture.root(|root, cx| root.close_new_chat(cx));
                }
                fixture.answer(Answer::Started);
                fixture.end();
            }
            let left = vec!["ours-1.txt".to_owned(), "ours-2.txt".to_owned()];
            assert_eq!(fixture.written(), (vec![ONE.to_owned()], String::new(), left));
            let told = "2 files are still in New Message";
            if leaves {
                assert!(fixture.store.state().error.as_deref().is_some_and(|error| error.contains(told)));
                fixture.root(|root, cx| root.start_new_chat(cx));
            }
            assert!(fixture.shows(told));
            let first = fixture.new_chat.read(&fixture.app).composer.read(&fixture.app).draft.attachments[0].id.clone();
            fixture.with(|this, cx| this.event(&ComposerEvent::Remove(first), cx));
            assert!(fixture.shows("1 file is still in New Message"));
            fixture.click("new-chat-cancel");
            let (own, files) = (fixture.open().1, fixture.handed());
            assert_eq!((own.len(), files.len(), &*files[98], &*files[99]), (100, 100, "there-98.txt", "ours-0.txt"));
            fixture.nothing_goes();
            // Room for the next round.
            fixture.click("composer.handed.discard");
            assert!(fixture.handed().is_empty());
            fixture.conversation().update(&mut fixture.app, |composer, _| composer.draft.attachments.clear());
        }
    }

    #[test]
    fn without_the_conversation_everything_stays_until_the_next_click() {
        let Some(dir) = alone("without_the_conversation_everything_stays_until_the_next_click") else { return };
        let mut fixture = Fixture::sized(&dir, &[], 400.);
        let ours = fixture.files("ours", 2);
        fixture.drop_files(ours);
        fixture.write();
        let all = fixture.written();
        assert!(!fixture.there("new-chat-cancel"), "Back is the way out of one that was never sent");
        for (answer, doubt, leaves) in
            [(Answer::Refused, false, false), (Answer::Lost, true, true), (Answer::Refused, true, false)]
        {
            fixture.send();
            fixture.draw();
            let cancel = nd::test::by_test_id(&mut fixture.app, fixture.window, "new-chat-cancel").unwrap();
            assert!(!cancel.enabled);
            fixture.root(|root, cx| root.cancel_new_chat(cx));
            assert!(fixture.root.read(&fixture.app).new_chat.is_some(), "cancelled on its way");
            if leaves {
                fixture.root(|root, cx| root.close_new_chat(cx));
            }
            fixture.answer(answer);
            fixture.end();
            if leaves {
                assert!(fixture.store.state().error.as_deref().is_some_and(|error| error.contains("New Message")));
                fixture.root(|root, cx| root.start_new_chat(cx));
            }
            assert_eq!((fixture.written(), fixture.shows(UNCONFIRMED)), (all.clone(), doubt));
            assert!(fixture.shows("Discard") && fixture.there("new-chat-composer.send"));
            fixture.nothing_goes();
        }
        fixture.send();
        fixture.answer(Answer::Started);
        fixture.wait("the conversation", |fixture| fixture.root.read(&fixture.app).new_chat.is_none());
        assert_eq!((fixture.open().1, fixture.handed()), (Vec::new(), all.2));
        fixture.nothing_goes();
    }

    #[test]
    fn a_message_that_failed_can_be_thrown_away() {
        let Some(dir) = alone("a_message_that_failed_can_be_thrown_away") else { return };
        let mut fixture = Fixture::sized(&dir, &[], 400.);
        fixture.write();
        fixture.send();
        fixture.answer(Answer::Refused);
        fixture.end();
        fixture.click("new-chat-cancel");
        fixture.root(|root, cx| root.start_new_chat(cx));
        fixture.new_chat = fixture.root.read(&fixture.app).new_chat.clone().unwrap();
        assert_eq!(fixture.written(), (Vec::new(), String::new(), Vec::new()));
    }

    /// The account, the store that is stopped, and the one that takes its place, each before the
    /// answer, with the message on screen or left, and between the answer and the window.
    #[test]
    fn nothing_is_handed_to_what_was_not_there_at_the_click() {
        let Some(dir) = alone("nothing_is_handed_to_what_was_not_there_at_the_click") else { return };
        let cases = ["account", "nameless", "stop", "store"].into_iter();
        let cases = cases.flat_map(|change| [(change, false, false), (change, true, false), (change, false, true)]);
        for (n, (change, leaves, late)) in cases.enumerate() {
            let dir = dir.join(n.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let mut fixture = Fixture::new(&dir, &[ONE]);
            let ours = fixture.files("ours", 2);
            fixture.drop_files(ours);
            fixture.write();
            let all = fixture.written();
            fixture.send();
            if leaves {
                fixture.root(|root, cx| root.close_new_chat(cx));
            }
            if late {
                fixture.answered_behind_the_window();
            }
            let old = fixture.store.clone();
            let mut stopping = None;
            match change {
                "account" => fixture.name_account(ANOTHER),
                "nameless" => fixture.name_account(None),
                "stop" => {
                    let store = old.clone();
                    stopping = Some(crate::rt::handle().spawn(async move { store.stop().await }));
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    fixture.store = store(&fixture.petrel, &dir.join("other"));
                    Bridge::drain(&mut fixture.app, fixture.store.clone());
                }
            }
            if !late {
                fixture.answer(Answer::Started);
            }
            fixture.end();
            assert_eq!(fixture.written(), all, "{change}");
            let why = if change == "nameless" { NAMELESS } else { MOVED };
            assert_eq!(fixture.new_chat.read(&fixture.app).error.as_deref(), Some(why), "{change}");
            assert!(fixture.new_chat.read(&fixture.app).unconfirmed, "{change}");
            assert!(fixture.root.read(&fixture.app).unstarted.is_some(), "{change}");
            if let Some(stopping) = stopping {
                crate::rt::handle().block_on(stopping).unwrap();
            } else {
                fixture.root(|root, cx| root.close_new_chat(cx));
                fixture.select(ONE);
                assert_eq!((fixture.open().1, fixture.handed()), (Vec::new(), Vec::new()), "{change}");
            }
            fixture.nothing_goes();
            assert_eq!(fixture.creates(), 1);
        }
    }

    /// Files that wait in a conversation when its account or its store goes.
    #[test]
    fn files_that_wait_go_back_with_the_account_they_were_for() {
        let Some(dir) = alone("files_that_wait_go_back_with_the_account_they_were_for") else { return };
        for (n, change) in ["account", "nameless", "stop", "store", "busy"].into_iter().enumerate() {
            let dir = dir.join(n.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let mut fixture = Fixture::new(&dir, &[ONE]);
            let ours = fixture.files("ours", 2);
            fixture.drop_files(ours);
            fixture.write();
            fixture.send();
            fixture.answer(Answer::Started);
            fixture.end();
            let ours = vec!["ours-0.txt".to_owned(), "ours-1.txt".to_owned()];
            assert!(fixture.handed() == ours && fixture.there("composer.handed.send"));
            if change == "busy" {
                fixture.new_message();
                let more = fixture.files("more", 1);
                fixture.drop_files(more);
                fixture.write();
                fixture.send();
            }
            // The one that the window reports to.
            let old = fixture.store.clone();
            match change {
                "stop" => crate::rt::handle().block_on(fixture.store.stop()),
                "store" => {
                    fixture.store = store(&fixture.petrel, &dir.join("other"));
                    Bridge::drain(&mut fixture.app, fixture.store.clone());
                }
                "nameless" => fixture.name_account(None),
                _ => fixture.name_account(ANOTHER),
            }
            // A click that comes before the window knows.
            fixture.conversation().update(&mut fixture.app, |composer, cx| composer.click_send_handed(cx));
            assert!(fixture.uploads() == 0 && fixture.store.pending_sends() == 0, "{change}");
            fixture.root(|_, cx| cx.notify());
            assert!(!fixture.there("composer.handed.send"), "{change}");
            assert!(old.state().error.as_deref().is_some_and(|error| error.contains("in New Message")), "{change}");
            if change == "busy" {
                assert_eq!(fixture.written().2, ["more-0.txt"]);
                fixture.root(|root, cx| root.show_waiting(cx));
                assert_eq!(fixture.root.read(&fixture.app).waiting.len(), 1, "one that is on its way stays");
                fixture.answer(Answer::Started);
                fixture.end();
                fixture.draw();
                assert_eq!(fixture.written().2, ["more-0.txt"]);
                fixture.click("new-chat-waiting");
                fixture.new_chat = fixture.root.read(&fixture.app).new_chat.clone().unwrap();
            } else {
                fixture.new_message();
            }
            assert_eq!(fixture.written(), (vec![ONE.to_owned()], String::new(), ours), "{change}");
            assert!(fixture.shows(if change == "nameless" { NAMELESS } else { MOVED }), "{change}");
            assert!(fixture.root.read(&fixture.app).unstarted.is_some());
            fixture.root(|root, cx| root.close_new_chat(cx));
            if change != "stop" {
                fixture.select(ONE);
                assert_eq!((fixture.open().1, fixture.handed()), (Vec::new(), Vec::new()), "{change}");
            }
            fixture.nothing_goes();
        }
    }

    /// Each with the one it was for, and what is being written keeps to its own.
    #[test]
    fn files_that_come_back_are_a_message_of_their_own() {
        let Some(dir) = alone("files_that_come_back_are_a_message_of_their_own") else { return };
        let mut fixture = Fixture::new(&dir, &[ONE]);
        for (chat, name) in [(ONE, "first"), (ELSEWHERE, "second")] {
            fixture.new_message();
            let files = fixture.files(name, 2);
            fixture.drop_files(files);
            fixture.write_to(chat);
            fixture.send();
            fixture.answer(Answer::Started);
            fixture.end();
        }
        const THIRD: &str = "+15555550177";
        fixture.new_message();
        let files = fixture.files("third", 1);
        fixture.drop_files(files);
        fixture.write_to(THIRD);
        let third = fixture.written();
        fixture.name_account(ANOTHER);
        fixture.root(|_, cx| cx.notify());
        fixture.draw();
        assert_eq!((fixture.written(), third.2.len()), (third.clone(), 1));
        assert!(fixture.shows("2 other new messages are waiting"));

        let back = |chat: &str, name: &str| {
            (vec![chat.to_owned()], String::new(), vec![format!("{name}-0.txt"), format!("{name}-1.txt")])
        };
        for expected in [back(ONE, "first"), back(ELSEWHERE, "second"), third, back(ONE, "first")] {
            fixture.click("new-chat-waiting");
            fixture.new_chat = fixture.root.read(&fixture.app).new_chat.clone().unwrap();
            assert_eq!(fixture.written(), expected);
        }
        // Discarded, it takes nothing of the others along.
        for expected in [back(ELSEWHERE, "second").0, vec![THIRD.to_owned()]] {
            fixture.click("new-chat-cancel");
            fixture.new_message();
            assert_eq!(fixture.written().0, expected);
        }
        assert!(!fixture.there("new-chat-waiting"));
        fixture.nothing_goes();
    }

    /// The write ends in the middle, by the image event and by the clipboard's own tool.
    #[cfg(unix)]
    #[test]
    fn a_picture_that_does_not_fit_on_the_disk_leaves_nothing_there() {
        use std::os::unix::fs::PermissionsExt;
        let name = "a_picture_that_does_not_fit_on_the_disk_leaves_nothing_there";
        let Some(dir) = crate::composer::tests::alone_on_a_full_disk("new_chat", name) else { return };
        std::fs::create_dir(dir.join("bin")).unwrap();
        let script = dir.join("bin/wl-paste");
        let print = "#!/bin/sh\n[ \"$1\" = --list-types ] && echo image/png || head -c 8388608 /dev/zero\n";
        std::fs::write(&script, print).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut fixture = Fixture::new(&dir, &[]);
        let pictures = || {
            let cache = std::fs::read_dir(messages_core::config::attachments_dir()).into_iter().flatten();
            let names = cache.map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned());
            names.filter(|name| name.starts_with("paste")).collect::<Vec<_>>()
        };
        let picture = PastedImage { bytes: vec![0; 8 << 20].into(), mime: "image/png".into() };
        fixture.with(|this, cx| this.event(&ComposerEvent::Images(vec![picture]), cx));
        let start = Instant::now();
        while !fixture.shows("Could not be saved") {
            assert!(start.elapsed() < Duration::from_secs(30));
            fixture.pump();
        }
        assert_eq!(pictures(), Vec::<String>::new());
        if cfg!(target_os = "linux") {
            let composer = fixture.new_chat.read(&fixture.app).composer.clone();
            composer.update(&mut fixture.app, |composer, cx| composer.paste(cx));
            fixture.wait("the refusal", |fixture| {
                fixture.store.state().error.as_deref().is_some_and(|error| error.contains("could not be saved"))
            });
            assert_eq!(pictures(), Vec::<String>::new());
        }
    }

    #[test]
    fn files_that_wait_go_with_a_conversation_that_is_deleted() {
        let Some(dir) = alone("files_that_wait_go_with_a_conversation_that_is_deleted") else { return };
        for (n, shown) in [ONE, ELSEWHERE].into_iter().enumerate() {
            let dir = dir.join(n.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let mut fixture = Fixture::new(&dir, &[ONE]);
            let theirs = fixture.file("theirs.txt");
            fixture.drop_files(vec![theirs.clone()]);
            fixture.paste();
            let written = fixture.pictures().pop().unwrap();
            fixture.write();
            fixture.send();
            fixture.answer(Answer::Started);
            fixture.end();
            assert_eq!(fixture.handed().len(), 2);
            fixture.select(shown);
            fixture.draw();
            assert!(written.exists() && fixture.conversation().read(&fixture.app).first_handed().is_some());
            {
                let mut world = fixture.petrel.world.lock();
                world.chats.retain(|chat| chat.guid != ONE);
                world.tell(petrel_proto::EventBody::ChatRemoved { guid: ONE.into() });
            }
            fixture.wait("the end of the conversation", |fixture| fixture.store.state().chat(ONE).is_none());
            fixture.draw();
            assert!(fixture.conversation().read(&fixture.app).first_handed().is_none());
            assert!(!written.exists() && theirs.exists());
            assert!(fixture.root.read(&fixture.app).unstarted.is_none());
            fixture.nothing_goes();
        }
    }

    /// Whichever conversation is open when the files come.
    #[test]
    fn return_sends_what_is_typed_whatever_was_handed_over() {
        let Some(dir) = alone("return_sends_what_is_typed_whatever_was_handed_over") else { return };
        let mut fixture = Fixture::new(&dir, &[ONE]);
        for (round, chat) in [ELSEWHERE, ONE].into_iter().enumerate() {
            fixture.new_message();
            let ours = fixture.files("ours", 1);
            fixture.drop_files(ours);
            fixture.write();
            fixture.send();
            fixture.answered_behind_the_window();
            fixture.root(|root, cx| root.close_new_chat(cx));
            crate::rt::handle().block_on(fixture.store.select_chat(Some(chat)));
            fixture.conversation().update(&mut fixture.app, |composer, cx| composer.sync(cx));
            fixture.type_there("typed there");
            fixture.end();
            fixture.submit();
            let sent = format!("POST chats/{chat}/messages");
            fixture.wait("the text", |fixture| {
                fixture.petrel.world.lock().count(&sent) == 1 && fixture.store.pending_sends() == 0
            });
            assert_eq!(fixture.conversation().read(&fixture.app).draft.text.as_ref(), "");
            fixture.select(ONE);
            assert_eq!(fixture.handed().len(), round + 1);
            fixture.submit();
            fixture.nothing_goes();
        }
    }

    /// Cancelled, left, removed one by one or discarded in the conversation. Nothing else is
    /// removed, and what was sent stays for the upload.
    #[test]
    fn a_pasted_picture_leaves_nothing_on_disk_unless_it_is_sent() {
        let Some(dir) = alone("a_pasted_picture_leaves_nothing_on_disk_unless_it_is_sent") else { return };
        let mut fixture = Fixture::new(&dir, &[ONE]);
        let theirs = fixture.file("theirs.png");
        for end in ["cancel", "leave", "remove", "too late", "discard", "remove there", "send"] {
            fixture.new_message();
            fixture.drop_files(vec![theirs.clone()]);
            fixture.paste();
            let written = fixture.pictures().pop().unwrap();
            assert_eq!(std::fs::read(&written).unwrap(), b"pixels");
            match end {
                "cancel" => fixture.click("new-chat-cancel"),
                "leave" => fixture.root(|root, cx| root.close_new_chat(cx)),
                "remove" => {
                    let composer = fixture.new_chat.read(&fixture.app).composer.read(&fixture.app);
                    let id = composer.draft.attachments[1].id.clone();
                    fixture.click(&format!("new-chat-composer.remove.{id}"));
                    assert!(!written.exists(), "{end}");
                }
                "too late" => {
                    let picture = PastedImage { bytes: Arc::from(&b"pixels"[..]), mime: "image/png".into() };
                    fixture.with(|this, cx| this.event(&ComposerEvent::Images(vec![picture]), cx));
                    fixture.root(|root, cx| root.cancel_new_chat(cx));
                    fixture.new_message();
                    let start = Instant::now();
                    while start.elapsed() < Duration::from_millis(300) {
                        fixture.pump();
                    }
                    let cache = std::fs::read_dir(written.parent().unwrap()).unwrap();
                    let left: Vec<_> = cache
                        .map(|entry| entry.unwrap().file_name())
                        .filter(|name| name.to_string_lossy().starts_with("pasted-"))
                        .collect();
                    assert!(left.is_empty(), "{left:?}");
                }
                _ => {
                    fixture.write();
                    fixture.send();
                    fixture.answer(Answer::Started);
                    fixture.end();
                    assert!(written.exists());
                    match end {
                        "discard" => fixture.click("composer.handed.discard"),
                        "send" => fixture.click("composer.handed.send"),
                        _ => {
                            while let Some(id) = fixture.conversation().read(&fixture.app).first_handed() {
                                fixture.click(&format!("composer.handed.remove.{id}"));
                            }
                        }
                    }
                    assert!(fixture.handed().is_empty());
                }
            }
            fixture.new_message();
            fixture.root(|root, cx| root.close_new_chat(cx));
            assert_eq!(written.exists(), end == "send", "{end}");
            assert!(theirs.exists());
        }
        fixture.wait("the upload", |fixture| fixture.uploads() == 2 && fixture.store.pending_sends() == 0);
        assert!(fixture.petrel.world.lock().uploads.values().any(|bytes| bytes == b"pixels"));
    }

    /// `wl-paste` is a script of the test's own.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_image_from_the_clipboard_goes_with_the_message_and_a_copied_file_does_not() {
        use std::os::unix::fs::PermissionsExt;
        let Some(dir) = alone("an_image_from_the_clipboard_goes_with_the_message_and_a_copied_file_does_not") else {
            return;
        };
        std::fs::create_dir(dir.join("bin")).unwrap();
        let script = dir.join("bin/wl-paste");
        let mut fixture = Fixture::new(&dir, &[]);
        let theirs = fixture.file("theirs.png");
        for (types, printed, stays) in
            [("image/png", "pixels".to_owned(), false), ("text/uri-list", format!("file://{}", theirs.display()), true)]
        {
            let body = format!("#!/bin/sh\n[ \"$1\" = --list-types ] && echo {types} || printf '{printed}'\n");
            std::fs::write(&script, body).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            fixture.new_message();
            let composer = fixture.new_chat.read(&fixture.app).composer.clone();
            composer.update(&mut fixture.app, |composer, cx| composer.paste(cx));
            fixture.wait("the paste", |fixture| {
                let composer = fixture.new_chat.read(&fixture.app).composer.read(&fixture.app);
                composer.all_saved() && !composer.draft.attachments.is_empty()
            });
            let file = fixture.pictures().pop().unwrap();
            assert!(file.exists() && (file == theirs) == stays);
            drop(composer);
            fixture.click("new-chat-cancel");
            fixture.new_message();
            assert_eq!(file.exists(), stays);
        }
    }

    #[test]
    fn a_conversation_that_started_ends_only_its_own_message() {
        let Some(dir) = alone("a_conversation_that_started_ends_only_its_own_message") else { return };
        let mut fixture = Fixture::new(&dir, &[]);
        fixture.write();
        fixture.send();
        // Another one on screen, however it got there.
        let other = fixture.root(|root, cx| {
            let weak = cx.weak_entity();
            let other = cx.new(|cx| NewChat::new(weak, cx));
            root.new_chat = Some(other.clone());
            other
        });
        fixture.answer(Answer::Started);
        fixture.wait("the conversation", |fixture| fixture.root.read(&fixture.app).unstarted.is_none());
        assert!(fixture.root.read(&fixture.app).new_chat.as_ref() == Some(&other));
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
