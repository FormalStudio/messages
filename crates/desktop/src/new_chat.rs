//! A new conversation: recipients in a To: row, suggestions from contacts and existing
//! one-to-one chats, the first message, send. Shown in place of the conversation; Escape or a
//! successful send closes it.

use messages_core::format::format_address;
use nd::prelude::*;

use crate::bridge;
use crate::composer::save_images;
use crate::root::Root;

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
struct Recipient {
    address: String,
    name: Option<String>,
}

pub struct NewChat {
    /// The To: field takes focus on the first frame.
    focus: bool,
    root: WeakEntity<Root>,
    query: SharedString,
    draft: Draft,
    recipients: Vec<Recipient>,
    busy: bool,
    /// Why the last try did not start one, as far as the store knows.
    error: Option<String>,
}

impl NewChat {
    pub fn new(root: WeakEntity<Root>, _cx: &mut Context<Self>) -> Self {
        Self {
            focus: true,
            root,
            query: SharedString::default(),
            draft: Draft::default(),
            recipients: Vec::new(),
            busy: false,
            error: None,
        }
    }

    fn add(&mut self, address: String, name: Option<String>, cx: &mut Context<Self>) {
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
                    out.push(Recipient { address: address.clone(), name: Some(contact.name.clone()).filter(|name| !name.is_empty()) });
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

    /// Pasted, dropped or picked files and images.
    pub fn stage(&mut self, media: &ComposerEvent, cx: &mut Context<Self>) {
        if !self.busy {
            self.draft.apply(media);
        } else if let Some(store) = bridge::store(cx) {
            store.report("Not attached: the message is already on its way".to_owned());
        }
        cx.notify();
    }

    fn send(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.recipients.is_empty() {
            return;
        }
        if self.draft.text.trim().is_empty() {
            // The server starts a conversation with a text only.
            if !self.draft.attachments.is_empty() {
                self.error = Some("Write a message to start the conversation".to_owned());
                cx.notify();
            }
            return;
        }
        let Some(store) = bridge::store(cx) else { return };
        let addresses: Vec<String> = self.recipients.iter().map(|r| r.address.clone()).collect();
        let text = self.draft.text.trim().to_owned();
        self.busy = true;
        self.error = None;
        cx.notify();
        let attachments = self.draft.attachments.clone();
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move {
                let saved = save_images(messages_core::config::attachments_dir(), attachments).await;
                let saved = saved.map_err(|error| {
                    let why = format!("Not sent: the image could not be saved ({error})");
                    store.report(why.clone());
                    why
                })?;
                let chat = store.create_chat(&addresses, &text).await?;
                for path in saved.into_iter().filter_map(|attachment| attachment.path) {
                    store.send_attachment(&chat, &path, None);
                }
                Ok(())
            },
            |this, result: Result<(), String>, cx| {
                this.busy = false;
                match result {
                    Ok(()) => {
                        if let Some(root) = this.root.upgrade() {
                            root.update(cx, |root, cx| root.close_new_chat(cx));
                        }
                    }
                    Err(error) => {
                        tracing::warn!("new chat: {error}");
                        this.error = Some(error);
                    }
                }
                cx.notify();
            },
        );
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
        let ready = !self.recipients.is_empty() && !self.draft.text.trim().is_empty() && !self.busy;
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
                        .tooltip(format!("Remove {label_text}"))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if index < this.recipients.len() {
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
                        .child(button("new-chat-cancel", "Cancel").on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                if let Some(root) = this.root.upgrade() {
                                    root.update(cx, |root, cx| root.close_new_chat(cx));
                                }
                            },
                        ))),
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
                                if this.query.is_empty() && this.recipients.pop().is_some() {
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
                    })
                    .children(self.error.clone().map(|error| label(error).tone(LabelTone::Danger).mx_4())),
            )
            .child(
                div().px_4().py_2().child(
                    composer("new-chat-composer", &self.draft)
                        .placeholder(if self.recipients.is_empty() { "Add someone first" } else { "iMessage" })
                        .disabled(self.busy)
                        .without_attach()
                        .on_event(cx.listener(move |this, e: &ComposerEvent, _, cx| {
                            match e {
                                ComposerEvent::Send => this.send(cx),
                                ComposerEvent::Images(_) | ComposerEvent::Files(_) => this.stage(e, cx),
                                _ => {
                                    this.draft.apply(e);
                                }
                            }
                            cx.notify();
                        })),
                ),
            )
            .when(!ready, |col| col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use messages_core::config::Config;
    use messages_core::demo::DemoTransport;
    use messages_core::{MessagesStore, StoreOptions};
    use nd::components::forms::PastedImage;
    use nd::test::TestApp;
    use nd::theme::{Preset, ThemeRegistry, ThemeState};

    use crate::composer::tests::alone_in;

    const GUID: &str = "iMessage;-;+15555550100";

    /// The demo with a new message to someone unknown open.
    fn open() -> (TestApp, MessagesStore, Entity<Root>, Entity<NewChat>) {
        let mut app = TestApp::new();
        app.set_global(ThemeState(ThemeRegistry::new(Preset::Adwaita)));
        bridge::Bridge::install(&mut app);
        let options = StoreOptions { reconcile_every_ms: Some(0), warm_chats: Some(0), ..StoreOptions::default() };
        let store = MessagesStore::new(Arc::new(DemoTransport::new()), options, crate::rt::handle());
        crate::rt::handle().block_on(store.start());
        let shown = store.clone();
        let window = app.open_window(nd::test::Size { width: 800., height: 600. }, |window, cx| {
            cx.new(|cx| Root::with_store(Config { demo: true, ..Config::default() }, shown, window, cx))
        });
        bridge::set_store(&mut app, store.clone());
        let root = window.root().clone();
        root.update(&mut app, |root, cx| root.start_new_chat(cx));
        let new_chat = root.read(&app).new_chat.clone().unwrap();
        new_chat.update(&mut app, |this, cx| this.add("+15555550100".into(), None, cx));
        (app, store, root, new_chat)
    }

    fn until(app: &mut TestApp, what: &str, done: impl Fn(&App) -> bool) {
        let start = Instant::now();
        while !done(app) {
            assert!(start.elapsed() < Duration::from_secs(20), "still waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
            nd::system::run_pending(app);
        }
    }

    fn pasted() -> ComposerEvent {
        ComposerEvent::Images(vec![PastedImage { bytes: Arc::from(&b"pixels"[..]), mime: "image/png".into() }])
    }

    #[test]
    fn what_is_attached_goes_after_the_first_message() {
        let Some(dir) = alone_in("new_chat", "what_is_attached_goes_after_the_first_message") else { return };
        let (mut app, store, root, new_chat) = open();
        let file = dir.join("notes.txt");
        std::fs::write(&file, b"notes").unwrap();
        new_chat.update(&mut app, |this, cx| {
            this.draft.text = "hello there".into();
            this.draft.apply(&pasted());
            this.draft.apply(&ComposerEvent::Files(vec![file]));
            this.send(cx);
        });
        until(&mut app, "the conversation", |app| root.read(app).new_chat.is_none());
        let state = store.state();
        let mine: Vec<_> = state.messages[GUID].iter().filter(|row| row.from_me).collect();
        assert_eq!(mine[0].text, "hello there");
        let files: Vec<_> = mine.iter().flat_map(|row| &row.attachments).map(|file| file.name.clone()).collect();
        assert!(files.len() == 2 && files[0].ends_with("Pasted image.png") && files[1] == "notes.txt", "{files:?}");
    }

    #[test]
    fn what_cannot_go_stays_attached_and_says_why() {
        let Some(dir) = alone_in("new_chat", "what_cannot_go_stays_attached_and_says_why") else { return };
        let (mut app, store, root, new_chat) = open();
        let file = dir.join("notes.txt");
        std::fs::write(&file, b"notes").unwrap();
        root.update(&mut app, |root, cx| root.attach_files(vec![file], cx));
        new_chat.update(&mut app, |this, cx| {
            this.draft.apply(&pasted());
            this.send(cx);
            assert_eq!(this.error.as_deref(), Some("Write a message to start the conversation"));
        });

        let images = messages_core::config::attachments_dir();
        std::fs::create_dir_all(images.parent().unwrap()).unwrap();
        std::fs::remove_dir_all(&images).ok();
        std::fs::write(&images, b"").unwrap();
        new_chat.update(&mut app, |this, cx| {
            this.draft.text = "hello there".into();
            this.send(cx);
        });
        until(&mut app, "the error", |app| !new_chat.read(app).busy);
        let this = new_chat.read(&app);
        let error = this.error.clone().unwrap_or_default();
        assert!(error.starts_with("Not sent: the image could not be saved ("), "{error}");
        assert_eq!((this.draft.text.as_ref(), this.draft.attachments.len()), ("hello there", 2));
        assert!(store.state().chat(GUID).is_none());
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
