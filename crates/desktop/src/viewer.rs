//! The conversation's pictures, videos and documents in nd's preview window. The thread owns what they are
//! and their downloads; this hands the window its items again whenever the thread is notified,
//! which goes on while a fullscreen preview keeps the thread itself from being drawn.

use messages_core::conversations::conversation_messages;
use nd::core::WindowId;
use nd::prelude::*;
use nd::preview::{COPY, Event, Form, ItemAction, OPEN, Preview as View, SAVE};

use crate::actions::AttachmentRef;
use crate::bridge;
use crate::previews::{Preview, PreviewContent, previews};
use crate::thread::{Done, Thread};

pub struct Viewer {
    view: Entity<View>,
    open: Option<Open>,
    items: Vec<Preview>,
}

struct Open {
    thread: WeakEntity<Thread>,
    chat: String,
    _watch: Subscription,
}

impl Viewer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let me = cx.weak_entity();
        let view = cx.new(|cx| View::new(Form::Window, cx));
        view.update(cx, |view, cx| {
            // An item that is not here yet is fetched first.
            let actions = [ItemAction::save(), ItemAction::copy(), ItemAction::open(None)];
            view.set_actions(actions.map(ItemAction::any_state), cx);
            view.on_event(move |event, cx| {
                me.update(cx, |this, cx| this.heard(event, cx));
            });
        });
        Self { view, open: None, items: Vec::new() }
    }

    /// Shows the attachment `guid` of the conversation `thread` has open, in a window over
    /// `parent`. Not while the thread is being updated: its messages are read here.
    pub fn show(&mut self, thread: &Entity<Thread>, guid: &str, parent: WindowId, cx: &mut Context<Self>) {
        let Some(chat) = bridge::store(cx).and_then(|store| store.state().selected_chat.clone()) else { return };
        let watch = cx.observe(thread, |this, _, cx| this.sync(cx));
        self.open = Some(Open { thread: thread.downgrade(), chat, _watch: watch });
        self.sync(cx);
        self.view.update(cx, |view, cx| view.show(guid, cx));
        match self.view.read(cx).window_id() {
            Some(window) => cx.activate_window(window),
            None => nd::preview::open(&self.view, parent, cx),
        }
    }

    #[cfg(test)]
    pub fn showing(&self, cx: &App) -> Option<String> {
        let view = self.view.read(cx);
        view.window_id()?;
        view.current().map(|item| item.id.to_string())
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let Some(open) = &self.open else { return };
        let items = open.thread.upgrade().and_then(|thread| {
            let store = bridge::store(cx)?;
            let state = store.state();
            (state.selected_chat.as_ref() == Some(&open.chat)).then(|| {
                previews(&conversation_messages(&state, &open.chat), thread.read(cx).media(), &state.downloads)
            })
        });
        let items = items.unwrap_or_default();
        if items.is_empty() {
            self.view.update(cx, |view, cx| view.close(cx));
        } else if items != self.items {
            self.view.update(cx, |view, cx| view.set_items(items.iter().map(Preview::item), cx));
            self.items = items;
        }
    }

    fn heard(&mut self, event: &Event, cx: &mut Context<Self>) {
        match event {
            Event::Current(id) => self.arrived(id, cx),
            Event::Retry(id) => self.on(id, cx, |thread, item, _, cx| thread.download(item, cx)),
            Event::Action { item, action } => match action.as_ref() {
                COPY => {
                    let done = self.says(COPY, item, Some("Copied"));
                    self.on(item, cx, |thread, item, _, cx| thread.copy_attachment(item, cx, done));
                }
                SAVE => {
                    let done = self.says(SAVE, item, None);
                    self.on(item, cx, |thread, item, window, cx| {
                        if let Some(window) = window {
                            thread.save_attachment(item, window, cx, done);
                        }
                    });
                }
                OPEN => {
                    let done = self.says(OPEN, item, None);
                    self.on(item, cx, |thread, item, _, cx| thread.open_attachment(item, cx, done));
                }
                _ => {}
            },
            // The window keeps its name and its Open button. Opening the file is the user's call: its
            // sender chose the name, and with it the program that would run.
            Event::CannotPlay(_) => {}
            // It arrives late: the window may show something again by now.
            Event::Close if self.view.read(cx).items().is_empty() => {
                self.follow(None, cx);
                self.open = None;
                self.items.clear();
            }
            // NativeDesktop navigates the supplied list. Only on-demand navigation emits Arrow.
            Event::Arrow(_) => {}
            Event::Close => {}
        }
    }

    /// Says in the window how `action` went for `item`, while that is still what it shows: that it
    /// failed and why, or `worked`.
    fn says(
        &self,
        action: &'static str,
        item: &str,
        worked: Option<&'static str>,
    ) -> impl FnOnce(Done, &mut App) + 'static {
        let (view, item) = (self.view.downgrade(), item.to_owned());
        move |done, cx| {
            view.update(cx, |view, cx| {
                if view.current().is_none_or(|current| current.id != item) {
                    return;
                }
                match (done, worked) {
                    (Err(error), _) => view.fail(action, error, cx),
                    (Ok(()), Some(label)) => view.confirm(action, label, cx),
                    (Ok(()), None) => {}
                }
            });
        }
    }

    /// The window went to the item `id`: fetches it, unless that failed before, which the window
    /// says beside its button for another try.
    fn arrived(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.view.read(cx).current().is_none_or(|item| item.id != id) {
            return;
        }
        self.follow(Some(id), cx);
        let wanted = self
            .items
            .iter()
            .find(|item| item.guid() == id)
            .is_some_and(|item| matches!(item.content, PreviewContent::Remote | PreviewContent::Loading(_)));
        if wanted {
            self.on(id, cx, |thread, item, _, cx| thread.join_download(item, cx));
        }
    }

    fn follow(&self, guid: Option<&str>, cx: &mut Context<Self>) {
        if let Some(open) = &self.open {
            open.thread.update(cx, |thread, cx| thread.follow_download(guid, cx));
        }
    }

    fn on(
        &self,
        guid: &str,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Thread, &AttachmentRef, Option<WindowId>, &mut Context<Thread>),
    ) {
        let window = self.view.read(cx).window_id();
        let item = self.items.iter().find(|item| item.guid() == guid);
        if let (Some(open), Some(item)) = (&self.open, item) {
            open.thread.update(cx, |thread, cx| f(thread, &item.reference, window, cx));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use messages_core::demo::DemoTransport;
    use messages_core::{MessagesStore, StoreOptions};
    use nd::prelude::gpui::Keystroke;
    use nd::preview::Content;
    use nd::test::{Size, TestApp};

    use super::*;
    use crate::bridge::Bridge;
    use crate::message::Media;

    /// Two pictures and a PDF, the second picture still on the server.
    const NADIA: &str = "iMessage;-;+34612345678";
    const HERE: &str = "demo-att-3";
    const REMOTE: &str = "demo-att-5";

    struct Main;

    impl Render for Main {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    struct Fixture {
        app: TestApp,
        store: MessagesStore,
        thread: Entity<Thread>,
        viewer: Entity<Viewer>,
        main: WindowId,
    }

    impl Fixture {
        fn new() -> Self {
            let mut app = TestApp::new();
            app.set_reduce_motion(true);
            Bridge::install(&mut app);
            let options = StoreOptions { reconcile_every_ms: Some(0), warm_chats: Some(0), ..StoreOptions::default() };
            let store = MessagesStore::new(Arc::new(DemoTransport::new()), options, crate::rt::handle());
            crate::rt::handle().block_on(store.start());
            crate::rt::handle().block_on(store.select_chat(Some(NADIA)));
            bridge::set_store(&mut app, store.clone());
            let thread = app.new(Thread::new);
            let viewer = app.new(Viewer::new);
            let main = app.open_window(Size { width: 800., height: 600. }, |_, cx| cx.new(|_| Main)).id();
            Self { app, store, thread, viewer, main }
        }

        fn show(&mut self, guid: &str) {
            let (thread, main) = (self.thread.clone(), self.main);
            self.viewer.clone().update(&mut self.app, |viewer, cx| viewer.show(&thread, guid, main, cx));
            self.app.run_until_idle();
        }

        /// The thread hears of a change of the store, as it does from the bridge.
        fn told(&mut self) {
            self.thread.clone().update(&mut self.app, |_, cx| cx.notify());
            self.app.run_until_idle();
        }

        fn window(&self) -> Option<WindowId> {
            self.viewer.read(&self.app).view.read(&self.app).window_id()
        }

        fn current(&self) -> Option<(String, Content)> {
            let view = self.viewer.read(&self.app).view.read(&self.app);
            view.current().map(|item| (item.id.to_string(), item.content.clone()))
        }

        fn press(&mut self, key: &'static str) {
            let window = self.window().expect("the preview's window");
            let _ = self.app.dispatch_keystroke(window, &Keystroke::parse(key).unwrap());
            self.app.run_until_idle();
        }

        /// The download's end reaches the store on its own thread.
        fn until_here(&mut self, guid: &str) {
            for _ in 0..500 {
                self.told();
                if self.current().is_some_and(|(id, content)| id == guid && matches!(content, Content::Ready(_))) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("{guid} never arrived: {:?}", self.current().map(|(id, _)| id));
        }
    }

    #[test]
    fn the_window_opens_on_the_item_and_steps_to_one_it_downloads() {
        let mut fixture = Fixture::new();
        fixture.show(HERE);
        assert_ne!(fixture.window().expect("a window"), fixture.main);
        assert!(matches!(fixture.current(), Some((id, Content::Ready(_))) if id == HERE));
        fixture.press("right");
        assert_eq!(fixture.current().unwrap().0, REMOTE);
        fixture.until_here(REMOTE);
        fixture.press("left");
        assert_eq!(fixture.current().unwrap().0, HERE);
    }

    #[test]
    fn a_failed_item_says_why_and_is_fetched_again_on_retry() {
        let mut fixture = Fixture::new();
        let failed = Media {
            failed: [REMOTE.to_owned()].into(),
            errors: [(REMOTE.to_owned(), "offline".to_owned())].into(),
            ..Media::default()
        };
        fixture.thread.clone().update(&mut fixture.app, |thread, _| thread.set_media(failed));
        fixture.show(REMOTE);
        std::thread::sleep(std::time::Duration::from_millis(50));
        fixture.told();
        assert!(matches!(fixture.current(), Some((_, Content::Failed(why))) if why == "offline"));
        fixture.viewer.clone().update(&mut fixture.app, |viewer, cx| viewer.heard(&Event::Retry(REMOTE.into()), cx));
        fixture.until_here(REMOTE);
    }

    #[test]
    fn what_cannot_play_stays_in_the_window() {
        let mut fixture = Fixture::new();
        fixture.show(REMOTE);
        fixture.until_here(REMOTE);
        fixture
            .viewer
            .clone()
            .update(&mut fixture.app, |viewer, cx| viewer.heard(&Event::CannotPlay(REMOTE.into()), cx));
        fixture.app.run_until_idle();
        assert_eq!(fixture.current().unwrap().0, REMOTE);
        assert!(fixture.window().is_some());
    }

    #[test]
    fn what_failed_is_said_in_the_window() {
        let mut fixture = Fixture::new();
        fixture.show(REMOTE);
        fixture.until_here(REMOTE);
        let window = fixture.window().unwrap();
        let said = |fixture: &Fixture| {
            let tree = fixture.app.semantic_window(window).unwrap();
            tree.root.iter().any(|node| node.test_id.as_deref() == Some("nd-preview-failed"))
        };
        let opened = |fixture: &mut Fixture, outcome: Done| {
            let done = fixture.viewer.read(&fixture.app).says(OPEN, REMOTE, None);
            let thread = fixture.thread.clone();
            thread.update(&mut fixture.app, |thread, cx| thread.report(REMOTE.into(), outcome, cx, done));
            fixture.app.run_until_idle();
        };
        opened(&mut fixture, Ok(()));
        assert!(!said(&fixture));
        opened(&mut fixture, Err("Could not open: no app".into()));
        assert!(said(&fixture));
        assert!(fixture.thread.read(&fixture.app).media().errors.contains_key(REMOTE), "and on the bubble");

        // Of another item than the one shown, only its bubble says it.
        fixture.press("left");
        assert!(!said(&fixture));
        for (item, shown) in [(REMOTE, false), (HERE, true)] {
            let done = fixture.viewer.read(&fixture.app).says(SAVE, item, None);
            done(Err("Could not save: no space".into()), &mut fixture.app);
            fixture.app.run_until_idle();
            assert_eq!(said(&fixture), shown, "{item}");
        }
    }

    #[test]
    fn it_closes_with_its_conversation_and_opens_again() {
        let mut fixture = Fixture::new();
        fixture.show(HERE);
        crate::rt::handle().block_on(fixture.store.select_chat(None));
        fixture.told();
        assert_eq!(fixture.window(), None);
        assert!(fixture.viewer.read(&fixture.app).open.is_none());
        crate::rt::handle().block_on(fixture.store.select_chat(Some(NADIA)));
        fixture.show(HERE);
        assert_eq!(fixture.current().unwrap().0, HERE);
        fixture.press("escape");
        assert_eq!(fixture.window(), None);
        fixture.show(REMOTE);
        assert_eq!(fixture.current().unwrap().0, REMOTE);
    }
}
