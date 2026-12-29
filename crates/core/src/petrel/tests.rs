use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use petrel_proto as proto;
use proto::{EventBody, Part, Run};
use tokio::sync::{broadcast, mpsc};

use super::fake::{self, Petrel, World, features};
use super::map::to_message;
use super::*;
use crate::cache::StateCache;
use crate::contacts::ContactIndex;
use crate::findmy::MapSnapshotRequest;
use crate::model::*;
use crate::store::{FindMyState, Incoming, MessagesStore, StoreEvent, StoreOptions, now_ms};
use crate::testing::temp_dir;
use crate::transport::*;

const HOUR: Millis = 3_600_000;

fn transport(link: &str) -> Arc<PetrelTransport> {
    let server = Server::new(link, "").unwrap();
    Arc::new(
        PetrelTransport::new(PetrelOptions { server, attachments_dir: temp_dir("petrel").join("attachments") })
            .unwrap(),
    )
}

/// One chat, `a`, with three messages an hour apart.
async fn petrel() -> Petrel {
    let petrel = Petrel::start().await;
    {
        let mut world = petrel.world.lock();
        world.chats.push(fake::chat("a"));
        for (index, guid) in ["one", "two", "three"].into_iter().enumerate() {
            world.store(proto::Message {
                read_at: Some(now_ms()),
                ..fake::message(guid, "a", guid, now_ms() - (5 - index as Millis) * HOUR)
            });
        }
    }
    petrel
}

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never came: {what}");
}

/// The events up to the one `last` takes.
async fn told(
    events: &mut mpsc::UnboundedReceiver<TransportEvent>,
    last: impl Fn(&TransportEvent) -> bool,
) -> Vec<TransportEvent> {
    let mut seen = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .unwrap_or_else(|_| panic!("never came, after {seen:?}"))
            .unwrap();
        seen.push(event);
        if last(seen.last().unwrap()) {
            return seen;
        }
    }
}

fn caught_up(event: &TransportEvent) -> bool {
    *event == TransportEvent::CaughtUp
}

/// The messages among `events`, with whether each came again.
fn messages(events: &[TransportEvent]) -> Vec<(String, bool)> {
    let message = |event: &TransportEvent| match event {
        TransportEvent::Stored { message, replayed, .. } => Some((message.guid.clone(), *replayed)),
        _ => None,
    };
    events.iter().filter_map(message).collect()
}

struct App {
    store: MessagesStore,
    events: broadcast::Receiver<StoreEvent>,
}

impl App {
    async fn start(link: &str, options: StoreOptions) -> Self {
        let options = StoreOptions { warm_chats: Some(0), reconcile_every_ms: Some(0), ..options };
        let store = MessagesStore::new(transport(link), options, tokio::runtime::Handle::current());
        let events = store.events();
        store.start().await;
        Self { store, events }
    }

    async fn open(petrel: &Petrel) -> Self {
        let app = Self::start(&petrel.link, StoreOptions::default()).await;
        app.has(&["one", "two", "three"]).await;
        app
    }

    fn thread(&self) -> Vec<String> {
        self.store.state().messages.get("a").into_iter().flatten().map(|row| row.text.clone()).collect()
    }

    async fn has(&self, thread: &[&str]) {
        until(&format!("{thread:?}, there is {:?}", self.thread()), || self.thread() == thread).await;
    }

    fn news(&mut self) -> Vec<Incoming> {
        let mut news = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            if let StoreEvent::Incoming(incoming) = event {
                news.push(incoming);
            }
        }
        news
    }

    fn news_texts(&mut self) -> Vec<String> {
        self.news().into_iter().map(|news| news.message.text.clone()).collect()
    }
}

fn sends(world: &World) -> usize {
    world.count("POST chats/a/messages")
}

#[tokio::test]
async fn another_certificate_ends_every_connection_before_the_token() {
    let petrel = petrel().await;
    for resume in [false, true] {
        let transport = transport(&petrel.wrong_link());
        if resume {
            // Opens the stream first.
            transport.resume_from(StreamPoint { epoch: "first".into(), seq: 0 });
        }
        assert_eq!(transport.connect().await, Err(TransportError::Network(WRONG_SERVER.into())));
        assert_eq!(transport.server_info().await, Err(TransportError::Network(WRONG_SERVER.into())));
        let sent = transport.send_text(Cleared::unchecked(), "a", "hello", SendTextOptions::default()).await;
        assert_eq!(sent, Err(TransportError::Unsent(WRONG_SERVER.into())));
    }
    assert!(petrel.world.lock().requests.is_empty());
}

#[tokio::test]
async fn the_right_certificate_without_its_key_is_refused() {
    let petrel = Petrel::with_stolen_certificate().await;
    assert!(transport(&petrel.link).connect().await.is_err());
    assert!(petrel.world.lock().requests.is_empty());
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let petrel = petrel().await;
    let other = Petrel::start().await;
    petrel.world.lock().redirect = Some(Server::new(&other.link, "").unwrap().url(&["info"], &[]).into());
    let transport = transport(&petrel.link);
    assert!(matches!(transport.server_info().await, Err(TransportError::Network(_))));
    let sent = transport.send_text(Cleared::unchecked(), "a", "hello", SendTextOptions::default()).await;
    assert!(matches!(sent, Err(TransportError::Network(_))));
    assert!(other.world.lock().requests.is_empty());
}

#[tokio::test]
async fn a_dropped_stream_goes_on_where_it_was() {
    let petrel = petrel().await;
    let transport = transport(&petrel.link);
    let mut events = transport.subscribe();
    transport.connect().await.unwrap();
    let first = told(&mut events, caught_up).await;
    assert!(first.iter().any(|event| matches!(event, TransportEvent::Synced { chats } if chats.len() == 1)));

    petrel.world.lock().arrives(fake::message("live", "a", "live", now_ms()), None);
    assert_eq!(
        messages(&told(&mut events, |event| matches!(event, TransportEvent::Reached(point) if point.seq == 1)).await),
        [("live".into(), false)]
    );
    {
        let mut world = petrel.world.lock();
        world.hang_up();
        world.arrives(fake::message("missed", "a", "missed", now_ms()), None);
        world.arrives(fake::message("late", "a", "late", now_ms() - 2 * HOUR), Some(2 * HOUR));
    }
    let again = told(&mut events, caught_up).await;
    assert!(again.contains(&TransportEvent::Connection {
        status: ConnectionStatus::Offline,
        error: Some("The server closed the connection".into())
    }));
    assert_eq!(messages(&again), [("missed".into(), true), ("late".into(), true)]);
    assert!(!again.iter().any(|event| matches!(event, TransportEvent::Synced { .. })));
    petrel.world.lock().arrives(fake::message("after", "a", "after", now_ms()), None);
    assert_eq!(
        messages(&told(&mut events, |event| matches!(event, TransportEvent::Reached(_))).await),
        [("after".into(), false)]
    );
    assert_eq!(petrel.world.lock().count("GET sync"), 1);
}

#[tokio::test]
async fn what_the_journal_lost_is_read_anew() {
    for rebuilt in [false, true] {
        let petrel = petrel().await;
        let app = App::open(&petrel).await;
        {
            let mut world = petrel.world.lock();
            world.hang_up();
            world.store(fake::message("four", "a", "four", now_ms()));
            world.chats[0].unread = 1;
            if rebuilt {
                (world.info.epoch, world.info.seq) = ("second".into(), 0);
                world.journal.clear();
            } else {
                (world.info.seq, world.oldest) = (90, 80);
            }
        }
        app.has(&["one", "two", "three", "four"]).await;
        until("the dot", || app.store.state().chat("a").unwrap().unread).await;
        let world = petrel.world.lock();
        assert_eq!(world.count("GET sync"), 2);
        let point = StreamPoint { epoch: world.info.epoch.clone(), seq: world.info.seq };
        assert_eq!(app.store.state().stream, Some(point));
    }
}

#[tokio::test]
async fn an_event_nobody_can_read_starts_over() {
    let petrel = petrel().await;
    let transport = transport(&petrel.link);
    let mut events = transport.subscribe();
    transport.connect().await.unwrap();
    told(&mut events, caught_up).await;
    // A date where a number belongs.
    petrel.world.lock().say_raw(r#"{"seq":1,"type":"message_removed","guid":5}"#);
    let again = told(&mut events, caught_up).await;
    assert!(again.iter().any(|event| matches!(event, TransportEvent::Synced { .. })));
    // A type of a newer server is no reason to.
    petrel.world.lock().say_raw(r#"{"seq":1,"type":"tomorrow","what":5}"#);
    let next = told(&mut events, |event| matches!(event, TransportEvent::Reached(_))).await;
    assert_eq!(next, [TransportEvent::Reached(StreamPoint { epoch: "first".into(), seq: 1 })]);
}

#[tokio::test]
async fn a_relaunch_goes_on_from_the_disk() {
    let petrel = petrel().await;
    let dir = temp_dir("petrel-cache");
    let options = || StoreOptions { cache: Some(Arc::new(StateCache::new(&dir))), ..StoreOptions::default() };
    let app = App::start(&petrel.link, options()).await;
    app.has(&["one", "two", "three"]).await;
    app.store.stop().await;
    {
        let mut world = petrel.world.lock();
        world.arrives(fake::message("four", "a", "four", now_ms()), None);
        let mut read = world.arrives(fake::message("five", "a", "five", now_ms()), None);
        read.edited_at = Some(now_ms());
        read.parts = vec![fake::text(0, "five, edited")];
        world.messages[4] = read.clone();
        world.tell(EventBody::MessageChanged { message: Box::new(read), reaction: None });
    }
    let mut app = App::start(&petrel.link, options()).await;
    app.has(&["one", "two", "three", "four", "five, edited"]).await;
    until("the news", || app.store.state().stream.as_ref().is_some_and(|point| point.seq == 3)).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(app.news_texts(), ["four", "five"]);
    let world = petrel.world.lock();
    assert_eq!((world.count("GET sync"), world.count("GET chats/a/messages")), (1, 1));
}

#[tokio::test]
async fn a_lost_answer_is_asked_about_and_nothing_goes_twice() {
    let petrel = petrel().await;
    let app = App::open(&petrel).await;
    petrel.world.lock().answers_lost = 1;
    app.store.send("a", "hello", None);
    until("the send", || app.store.pending_sends() == 0).await;
    let world = petrel.world.lock();
    assert_eq!((sends(&world), world.messages.len()), (1, 4));
    let state = app.store.state();
    let row = state.messages["a"].last().unwrap();
    assert!(row.guid.starts_with("sent-") && row.error.is_none(), "{row:?}");
}

#[tokio::test]
async fn a_send_that_never_arrived_is_said_to_have_failed_and_stays_that_way() {
    let petrel = petrel().await;
    let app = App::open(&petrel).await;
    petrel.world.lock().sends_lost = 1;
    app.store.send("a", "hello", None);
    until("the end", || app.store.pending_sends() == 0).await;
    let id = {
        let state = app.store.state();
        let row = state.messages["a"].last().unwrap();
        assert_eq!((row.error.as_deref(), row.unconfirmed), (Some("It never reached the Mac"), false));
        row.guid.clone()
    };
    // The request itself, that hung in the network until now.
    let late = transport(&petrel.link);
    let options = SendTextOptions { temp_guid: Some(id.clone()), ..SendTextOptions::default() };
    assert!(late.send_text(Cleared::unchecked(), "a", "hello", options).await.is_err());
    assert_eq!(petrel.world.lock().messages.len(), 3);
    // Tried again it is another message.
    app.store.retry("a", &id);
    until("the send", || petrel.world.lock().messages.len() == 4).await;
}

#[tokio::test]
async fn a_new_journal_cannot_say_that_a_send_never_arrived() {
    let petrel = petrel().await;
    let transport = transport(&petrel.link);
    petrel.world.lock().info.epoch = "second".into();
    assert!(matches!(transport.send_outcome("lost", Some("first"), now_ms()).await, Err(TransportError::Network(_))));
    assert!(matches!(transport.send_outcome("lost", None, now_ms()).await, Err(TransportError::Network(_))));
    assert!(matches!(
        transport.send_outcome("other", Some("second"), now_ms()).await,
        Err(TransportError::Server { .. })
    ));
    petrel.world.lock().down = true;
    let away = self::transport(&petrel.link);
    assert!(matches!(away.send_outcome("lost", Some("second"), now_ms()).await, Err(TransportError::Network(_))));
}

#[tokio::test]
async fn a_send_from_long_ago_may_have_been_forgotten() {
    let petrel = petrel().await;
    let transport = transport(&petrel.link);
    let ago = |days: Millis| now_ms() - days * 24 * HOUR;
    for days in [25, 40] {
        assert!(matches!(
            transport.send_outcome("old", Some("first"), ago(days)).await,
            Err(TransportError::Network(_))
        ));
    }
    // Nothing says from now on that it was never sent.
    assert!(petrel.world.lock().sends.is_empty());
    assert!(matches!(
        transport.send_outcome("younger", Some("first"), ago(24)).await,
        Err(TransportError::Server { .. })
    ));
    // One it still knows is as good as ever.
    assert!(matches!(
        transport.send_outcome("younger", Some("first"), ago(28)).await,
        Err(TransportError::Server { .. })
    ));
}

#[tokio::test]
async fn a_slow_send_ends_over_the_stream() {
    for reached in [None, Some(proto::Reached::No), Some(proto::Reached::Unknown)] {
        let petrel = petrel().await;
        let app = App::open(&petrel).await;
        petrel.world.lock().slow = true;
        app.store.send("a", "hello", None);
        until("the request", || petrel.world.lock().sends.len() == 1).await;
        let id = petrel.world.lock().sends.keys().next().unwrap().clone();
        assert_eq!(app.store.pending_sends(), 1);
        {
            let mut world = petrel.world.lock();
            let state = match reached {
                None => proto::SendState::Sent {
                    message: Box::new(proto::Message {
                        from: None,
                        from_me: true,
                        ..fake::message("done", "a", "hello", now_ms())
                    }),
                },
                Some(reached) => proto::SendState::Failed { reached, reason: "Messages said no".into() },
            };
            let send = proto::Send { id: id.clone(), chat: Some("a".into()), state };
            world.sends.insert(id, send.clone());
            world.tell(EventBody::Send { send });
        }
        until("the end", || app.store.pending_sends() == 0).await;
        let state = app.store.state();
        let row = state.messages["a"].last().unwrap();
        assert_eq!(
            (row.error.is_some(), row.unconfirmed),
            (reached.is_some(), reached == Some(proto::Reached::Unknown))
        );
        assert_eq!(sends(&petrel.world.lock()), 1);
    }
}

#[tokio::test]
async fn a_send_for_another_certificate_does_not_leave() {
    let (petrel, other) = (petrel().await, petrel().await);
    let transport = transport(&petrel.link);
    let marks = |link: &str, account: &str| ServerMarks {
        account: account.into(),
        mac: MacMark::Certificate { certificate: Server::new(link, "").unwrap().certificate().to_owned() },
    };
    let here = looks_the_same(&*transport, Some(&marks(&petrel.link, "me@example.com")), drop).await;
    assert!(here.is_ok());
    for meant in [
        marks(&other.link, "me@example.com"),
        marks(&petrel.link, "you@example.com"),
        ServerMarks { account: "me@example.com".into(), mac: MacMark::Row { row: 1, guid: "one".into() } },
    ] {
        let answer = looks_the_same(&*transport, Some(&meant), drop).await;
        assert_eq!(answer.unwrap_err(), TransportError::Unsent(MAC_OTHER.into()), "{meant:?}");
    }
}

#[tokio::test]
async fn a_late_message_is_news_in_its_own_place() {
    let petrel = petrel().await;
    let mut app = App::open(&petrel).await;
    app.news();
    petrel.world.lock().arrives(fake::message("late", "a", "late", now_ms() - 7 * HOUR / 2), Some(7 * HOUR / 2));
    app.has(&["one", "two", "late", "three"]).await;
    assert_eq!(app.news_texts(), ["late"]);
    assert!(app.store.state().chat("a").unwrap().unread);
    // One that iCloud brings from long ago is none.
    petrel.world.lock().arrives(fake::message("old", "a", "old", now_ms() - 400 * HOUR), Some(400 * HOUR));
    app.has(&["old", "one", "two", "late", "three"]).await;
    assert!(app.news().is_empty());
}

#[tokio::test]
async fn news_from_while_away_waits_for_what_was_read_since() {
    let petrel = petrel().await;
    let mut app = App::open(&petrel).await;
    app.news();
    {
        let mut world = petrel.world.lock();
        world.hang_up();
        world.arrives(fake::message("hours ago", "a", "hours ago", now_ms() - 2 * HOUR), None);
        world.arrives(fake::message("held up", "a", "held up", now_ms() - HOUR), Some(HOUR));
        let mut read = world.arrives(fake::message("read", "a", "read", now_ms() - 50_000), None);
        read.read_at = Some(now_ms());
        world.tell(EventBody::MessageChanged { message: Box::new(read), reaction: None });
        world.arrives(fake::message("new", "a", "new", now_ms()), None);
    }
    app.has(&["one", "two", "three", "hours ago", "held up", "read", "new"]).await;
    let mut news = Vec::new();
    until("the news", || {
        news.extend(app.news_texts());
        !news.is_empty()
    })
    .await;
    assert_eq!(news, ["held up", "new"]);
}

#[tokio::test]
async fn a_reaction_is_news_and_goes_when_it_is_taken_back() {
    let petrel = petrel().await;
    let mut app = App::open(&petrel).await;
    app.news();
    let reaction = proto::Reaction {
        guid: "heart".into(),
        kind: proto::ReactionKind::Emoji,
        emoji: Some("\u{1F525}".into()),
        part: 0,
        from: Some("a".into()),
        from_me: false,
        date: now_ms(),
    };
    let on = |added: bool| {
        let mut world = petrel.world.lock();
        world.messages[0].reactions = if added { vec![reaction.clone()] } else { Vec::new() };
        let message = Box::new(world.messages[0].clone());
        world.tell(EventBody::MessageChanged {
            message,
            reaction: Some(proto::ReactionChange { reaction: reaction.clone(), added }),
        });
    };
    let tapbacks = |app: &App| app.store.state().messages["a"][0].tapbacks.len();
    on(true);
    until("the reaction", || tapbacks(&app) == 1).await;
    until("the point", || app.store.state().stream.as_ref().is_some_and(|point| point.seq == 1)).await;
    let news = app.news();
    assert_eq!(news.len(), 1);
    assert_eq!(news[0].message.reaction.as_ref().unwrap().emoji.as_deref(), Some("\u{1F525}"));
    assert_eq!(news[0].target.as_ref().unwrap().guid, "one");
    on(false);
    until("the end of it", || tapbacks(&app) == 0).await;
    assert!(app.news().is_empty());

    // Mine is there at once, and stays through news about something else.
    app.store.react("a", "one", TapbackKind::Like, ReactOptions::default()).await;
    on(true);
    until("both", || tapbacks(&app) == 2).await;
}

#[tokio::test]
async fn a_deleted_message_leaves_the_thread_and_the_list() {
    let petrel = petrel().await;
    let app = App::open(&petrel).await;
    {
        let mut world = petrel.world.lock();
        world.messages.pop();
        world.tell(EventBody::MessageRemoved { guid: "three".into() });
    }
    app.has(&["one", "two"]).await;
    assert_eq!(app.store.state().chat("a").unwrap().last_message.as_ref().unwrap().guid, "two");
}

#[tokio::test]
async fn what_the_mac_cannot_do_is_off_with_its_reason() {
    let petrel = petrel().await;
    {
        let mut world = petrel.world.lock();
        world.info.features = features(false, Some("Accessibility is off"));
        world.info.features[0].available = true;
        world.info.link.connected = Some(false);
    }
    let app = App::open(&petrel).await;
    {
        let state = app.store.state();
        assert_eq!(state.capabilities, Capabilities { send_text: true, ..Capabilities::default() });
        let off = &state.server.as_ref().unwrap().features.as_ref().unwrap().off;
        assert_eq!(
            (off.len(), off[0].name.as_str(), off[0].reason.as_str()),
            (17, "Sending files", "Accessibility is off")
        );
    }
    until("the word on it", || app.store.state().connection_error.is_some()).await;
    assert_eq!(app.store.state().status, ConnectionStatus::Online);
    petrel.world.lock().say(&proto::Event {
        seq: None,
        body: EventBody::Link { link: proto::Link { connected: Some(true), since: None, protected: true } },
    });
    until("the end of it", || app.store.state().connection_error.is_none()).await;

    let all = Capabilities { effects: false, facetime: false, focus_status: false, ..all_on() };
    let info = proto::Info { features: features(true, None), ..petrel.world.lock().info.clone() };
    assert_eq!(capabilities_for(Some(&map::to_server_info(&info))), all);
}

#[tokio::test]
async fn what_the_owner_allows_is_on_at_once() {
    let petrel = petrel().await;
    petrel.world.lock().info.features = features(false, Some("Accessibility is off"));
    let app = App::open(&petrel).await;
    assert!(!app.store.state().capabilities.send_text);
    let change = |available, reason| {
        petrel
            .world
            .lock()
            .say(&proto::Event { seq: None, body: EventBody::Features { features: features(available, reason) } })
    };
    change(true, None);
    until("the features", || app.store.state().capabilities.send_text).await;
    {
        let state = app.store.state();
        let server = state.server.as_ref().unwrap();
        assert_eq!((server.features.as_ref().unwrap().off.len(), server.macos_version.as_deref()), (0, Some("27.3")));
    }
    assert_eq!(petrel.world.lock().count("GET info"), 1);
    // What is asked before a send can be an answer from before the change.
    app.store.send("a", "hello", None);
    until("the send", || petrel.world.lock().messages.len() == 4).await;
    assert!(petrel.world.lock().count("GET info") > 1 && app.store.state().capabilities.send_text);
    change(false, Some("Not any more"));
    until("the end of them", || !app.store.state().capabilities.send_text).await;
    assert_eq!(app.store.state().off_message("Reactions"), "Reactions: Not any more");
}

fn all_on() -> Capabilities {
    let names = serde_json::to_value(Capabilities::default()).unwrap();
    let on: serde_json::Map<_, _> = names.as_object().unwrap().keys().map(|name| (name.clone(), true.into())).collect();
    serde_json::from_value(on.into()).unwrap()
}

#[tokio::test]
async fn the_mac_says_what_is_pinned_and_muted_until_it_is_said_here() {
    let petrel = petrel().await;
    {
        let mut world = petrel.world.lock();
        world.chats[0].pinned = true;
        world.chats[0].muted = true;
        world.chats.push(proto::Chat { pinned: true, ..fake::chat("b") });
    }
    let draft = crate::agent::ChatPrefs { draft: Some("hi".into()), ..Default::default() };
    let unpinned = crate::agent::ChatPrefs { pinned: Some(false), ..Default::default() };
    let prefs = HashMap::from([("a".to_owned(), draft), ("b".to_owned(), unpinned)]);
    let app = App::start(&petrel.link, StoreOptions { prefs, ..StoreOptions::default() }).await;
    let shown = |guid: &str| app.store.state().chat(guid).map(|chat| (chat.pinned, chat.muted));
    assert_eq!((shown("a"), shown("b")), (Some((true, true)), Some((false, false))));
    {
        let mut world = petrel.world.lock();
        let chat =
            Box::new(proto::Chat { last_message: world.messages.last().cloned().map(Box::new), ..fake::chat("a") });
        world.tell(EventBody::Chat { chat });
    }
    until("the change", || shown("a") == Some((false, false))).await;
}

#[tokio::test]
async fn pages_go_by_place_and_skip_nothing() {
    let petrel = petrel().await;
    let date = now_ms();
    for index in 0..7 {
        petrel.world.lock().store(fake::message(&format!("m{index}"), "b", &index.to_string(), date + index / 5));
    }
    let transport = transport(&petrel.link);
    let page = async |limit, before, offset| {
        let page = transport.load_messages("b", LoadMessagesOptions { limit, before, offset }).await.unwrap();
        (page.items.iter().map(|message| message.text.clone()).collect::<Vec<_>>().join(""), page.has_more)
    };
    assert_eq!(page(3, None, 0).await, ("456".into(), true));
    assert_eq!(page(3, Some(date), 0).await, ("234".into(), true));
    assert_eq!(page(3, Some(date), 3).await, ("01".into(), false));
    assert_eq!(page(3, Some(date - 1), 0).await, (String::new(), false));
}

#[tokio::test]
async fn a_download_says_how_much_of_the_file_is_here() {
    let petrel = petrel().await;
    let size = 300_000;
    petrel.world.lock().files.insert("clip".into(), vec![7; size]);
    let told = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let list = told.clone();
    let path = transport(&petrel.link)
        .attachment_path("clip", AttachmentPathOptions::default(), Arc::new(move |progress| list.lock().push(progress)))
        .await
        .unwrap();
    assert_eq!(std::fs::metadata(path).unwrap().len(), size as u64);
    let told = told.lock();
    let at = |received| Some(DownloadProgress { received, total: Some(size as u64) });
    assert_eq!((told[0], &told[told.len() - 2..]), (at(0), &[at(size as u64), None][..]));
}

#[tokio::test]
async fn contacts_come_once_and_their_photos_after() {
    let petrel = petrel().await;
    {
        let mut world = petrel.world.lock();
        world.contacts = vec![proto::Contact {
            id: "1".into(),
            name: "Ana Ruiz".into(),
            addresses: vec!["a".into()],
            photo: Some("v1".into()),
        }];
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(8, 8)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        world.files.insert("1".into(), png.clone());
        world.files.insert("group".into(), png);
        world.chats.push(proto::Chat { is_group: true, photo: Some("group".into()), ..fake::chat("g") });
    }
    crate::image::tests::decode_pictures();
    let app = App::open(&petrel).await;
    let state = || app.store.state();
    until("the photos", || {
        state().chat("a").unwrap().participants[0].avatar.is_some() && state().chat("g").unwrap().icon.is_some()
    })
    .await;
    assert_eq!(chat_title(state().chat("a").unwrap()), "Ana Ruiz");
    let icon = state().chat("g").unwrap().icon.clone().unwrap();
    assert!(std::path::Path::new(&icon).exists());
    app.store.transport().refresh_contacts().await.unwrap();
    let world = petrel.world.lock();
    assert_eq!((world.count("GET contacts/1/photo"), world.count("GET attachments/group")), (1, 1));
    assert_eq!(world.requests.iter().rfind(|request| request.line() == "GET contacts").unwrap().known, "\"1\"");
}

#[tokio::test]
async fn a_file_goes_up_under_the_id_of_its_send() {
    let petrel = petrel().await;
    let app = App::open(&petrel).await;
    let file = temp_dir("petrel-file").join("photo.png");
    std::fs::write(&file, b"not really a photo").unwrap();
    app.store.send_attachment("a", &file, None);
    until("the send", || app.store.pending_sends() == 0).await;
    let world = petrel.world.lock();
    assert_eq!(world.uploads.values().collect::<Vec<_>>(), [b"not really a photo"]);
    let state = app.store.state();
    let sent = state.messages["a"].last().unwrap();
    assert_eq!(
        (sent.error.as_ref(), sent.attachments[0].name.as_str(), sent.attachments[0].local_path.as_ref()),
        (None, "photo.png", Some(&file))
    );
}

#[tokio::test]
async fn a_file_with_a_name_the_mac_cannot_use_gets_another() {
    let petrel = petrel().await;
    let app = App::open(&petrel).await;
    let dir = temp_dir("petrel-names");
    let long = format!("{}.png", "é".repeat(120));
    for (count, (name, sent)) in
        [("at 12:30.png", "at 12-30.png"), (".hidden", "_hidden"), (&long, &format!("{}.png", "é".repeat(98)))]
            .into_iter()
            .enumerate()
    {
        std::fs::write(dir.join(name), b"x").unwrap();
        app.store.send_attachment("a", &dir.join(name), None);
        until("the send", || app.store.pending_sends() == 0 && petrel.world.lock().messages.len() == 4 + count).await;
        let world = petrel.world.lock();
        assert!(
            matches!(&world.messages.last().unwrap().parts[0], Part::Attachment { attachment, .. } if attachment.name == *sent),
            "{name}"
        );
    }
}

#[tokio::test]
async fn a_reply_and_a_reaction_go_to_the_first_part_there_is() {
    let petrel = petrel().await;
    let video = proto::Attachment { guid: "file".into(), name: "a.mov".into(), ready: true, ..Default::default() };
    let parts = vec![Part::Attachment { index: 1, attachment: video }];
    petrel.world.lock().store(proto::Message { parts, ..fake::message("hers", "a", "", now_ms()) });
    let transport = transport(&petrel.link);
    let options = SendTextOptions { reply_to: Some("hers".into()), ..Default::default() };
    transport.send_text(Cleared::unchecked(), "a", "nice", options).await.unwrap();
    transport.react(Cleared::unchecked(), "a", "hers", TapbackKind::Like, ReactOptions::default()).await.unwrap();
    let world = petrel.world.lock();
    let bodies = world.requests.iter().filter(|request| request.method == "POST");
    let bodies: Vec<serde_json::Value> = bodies.map(|request| serde_json::from_slice(&request.body).unwrap()).collect();
    assert_eq!(bodies[0]["reply_to"]["part"], 1);
    assert_eq!(bodies[1]["part"], 1);
}

#[tokio::test]
async fn an_edit_takes_the_text_and_unsending_takes_all_of_it() {
    let petrel = petrel().await;
    let photo = proto::Attachment {
        guid: "file".into(),
        name: "a.png".into(),
        mime: "image/png".into(),
        ready: true,
        ..Default::default()
    };
    let parts = vec![Part::Attachment { index: 0, attachment: photo }, fake::text(1, "caption")];
    petrel.world.lock().store(proto::Message {
        from_me: true,
        from: None,
        parts,
        ..fake::message("mine", "a", "", now_ms())
    });
    let transport = transport(&petrel.link);
    let edited =
        transport.edit_message(Cleared::unchecked(), "a", "mine", "better", EditOptions::default()).await.unwrap();
    assert_eq!((edited.text.as_str(), edited.attachments.len()), ("better", 1));
    transport.unsend_message(Cleared::unchecked(), "a", "mine", None).await.unwrap();
    assert!(petrel.world.lock().messages.last().unwrap().parts.iter().all(|part| matches!(part, Part::Unsent { .. })));

    petrel.world.lock().refuse = Some((501, proto::ErrorCode::Unavailable, "Accessibility is off"));
    let refused = transport.unsend_message(Cleared::unchecked(), "a", "mine", Some(0)).await;
    assert_eq!(refused, Err(TransportError::Server { status: 501, message: "Accessibility is off".into() }));
}

#[tokio::test]
async fn a_new_chat_is_there_once_its_first_message_is() {
    let petrel = petrel().await;
    let app = App::open(&petrel).await;
    petrel.world.lock().answers_lost = 1;
    app.store.create_chat(&["b@example.com".into()], "hello").await.unwrap();
    let state = app.store.state();
    assert_eq!(state.selected_chat.as_deref(), Some("b@example.com"));
    assert_eq!(petrel.world.lock().count("POST chats"), 1);
}

#[tokio::test]
async fn a_search_names_what_it_is_for() {
    let petrel = petrel().await;
    let transport = transport(&petrel.link);
    let filters =
        SearchFilters { chat_guids: Some(vec!["a".into()]), senders: vec!["a".into()], ..SearchFilters::default() };
    let found = transport.search_messages("T", &filters).await.unwrap();
    assert_eq!(found.iter().map(|message| message.text.as_str()).collect::<Vec<_>>(), ["three", "two"]);
    let nowhere = SearchFilters { chat_guids: Some(Vec::new()), ..SearchFilters::default() };
    assert!(transport.search_messages("T", &nowhere).await.unwrap().is_empty());
    assert_eq!(petrel.world.lock().count("GET search"), 1);
}

fn mapped(raw: &proto::Message) -> Message {
    to_message(raw, &ContactIndex::default(), &HashMap::new())
}

#[test]
fn rich_text_keeps_its_formatting() {
    let run = |text: &str| Run { text: text.into(), ..Run::default() };
    let runs = vec![
        run("Hi "),
        Run { mention: Some("ana@example.com".into()), ..run("Ana") },
        Run { bold: true, italic: true, underline: true, strike: true, ..run(" now") },
        Run { effect: Some(5), link: Some("https://example.com".into()), ..run(" big ") },
    ];
    let message = mapped(&proto::Message {
        parts: vec![Part::Text { index: 0, runs }],
        subject: Some(" On ".into()),
        ..fake::message("m", "a", "", 1)
    });
    assert_eq!((message.text.as_str(), message.subject.as_deref()), ("Hi Ana now big", Some("On")));
    let Some([MessagePart::Text { runs }]) = message.parts.as_deref() else { panic!("{:?}", message.parts) };
    assert_eq!(runs[1].mention.as_deref(), Some("ana@example.com"));
    assert!(runs[2].bold && runs[2].italic && runs[2].underline && runs[2].strike);
    assert_eq!((runs[3].effect, runs[3].link.as_deref()), (Some(TextEffect::Big), Some("https://example.com")));
    assert_eq!(mapped(&fake::message("m", "a", "plain", 1)).parts, None);
}

#[test]
fn attachments_stickers_and_replies_name_what_they_belong_to() {
    let file = |guid: &str, ready| proto::Attachment {
        guid: guid.into(),
        name: "a.heic".into(),
        mime: "image/heic".into(),
        bytes: 9,
        width: Some(4),
        height: Some(3),
        sticker: false,
        ready,
    };
    let parts = vec![
        Part::Attachment { index: 0, attachment: file("here", true) },
        fake::text(1, "look"),
        Part::Attachment { index: 2, attachment: file("coming", false) },
    ];
    let on = Some(proto::PartRef { message: "other".into(), part: 1 });
    let message = mapped(&proto::Message {
        parts,
        reply_to: on.clone(),
        effect: Some("effect".into()),
        audio: true,
        ..fake::message("m", "a", "", 1)
    });
    assert_eq!(
        message.attachments.iter().map(|file| (file.guid.as_str(), file.bytes, file.width)).collect::<Vec<_>>(),
        [("here", 9, Some(4))]
    );
    assert!(message.attachment_pending && message.is_audio);
    assert_eq!((message.reply_to.as_deref(), message.effect.as_deref()), (Some("other"), Some("effect")));
    let Some([MessagePart::Attachment { guid, part: 0 }, MessagePart::Text { .. }]) = message.parts.as_deref() else {
        panic!("{:?}", message.parts)
    };
    assert_eq!(guid, "here");

    let sticker =
        Part::Attachment { index: 0, attachment: proto::Attachment { sticker: true, ..file("sticker", true) } };
    let message = mapped(&proto::Message { parts: vec![sticker], sticker_on: on, ..fake::message("m", "a", "", 1) });
    assert_eq!((message.sticker_for.as_deref(), message.attachments[0].is_sticker), (Some("other"), true));
}

#[test]
fn receipts_edits_and_unsent_parts_say_what_is_left() {
    let whole = proto::Message {
        from: None,
        from_me: true,
        delivered_at: Some(2),
        read_at: Some(3),
        edited_at: Some(4),
        delivered_quietly: true,
        notified: true,
        error: Some(22),
        ..fake::message("m", "a", "left", 1)
    };
    let message = mapped(&whole);
    assert_eq!(
        (message.sender, message.date_delivered, message.date_read, message.date_edited),
        (None, Some(2), Some(3), Some(4))
    );
    assert_eq!(
        (message.delivered_quietly, message.notified, message.error.as_deref()),
        (Some(true), Some(true), Some("Not delivered (error 22)"))
    );
    let part = mapped(&proto::Message {
        unsent_at: Some(5),
        parts: vec![Part::Unsent { index: 0 }, fake::text(1, "left")],
        ..whole.clone()
    });
    assert_eq!((part.text.as_str(), part.date_retracted), ("left", None));
    let gone = mapped(&proto::Message { unsent_at: Some(5), parts: vec![Part::Unsent { index: 0 }], ..whole });
    assert_eq!((gone.text.as_str(), gone.date_retracted), ("", Some(5)));
}

#[test]
fn reactions_are_on_their_part_and_a_sticker_is_none() {
    use proto::ReactionKind::*;
    let reaction = |kind, part| proto::Reaction {
        guid: format!("{kind:?}"),
        kind,
        emoji: (kind == Emoji).then(|| "\u{1F525}".into()),
        part,
        from: Some("b".into()),
        from_me: false,
        date: 1,
    };
    let reactions = vec![
        reaction(Love, 0),
        reaction(Emoji, 2),
        reaction(Sticker, 0),
        proto::Reaction { from: None, from_me: true, ..reaction(Question, 1) },
    ];
    let tapbacks = mapped(&proto::Message { reactions, ..fake::message("m", "a", "x", 1) }).tapbacks;
    let shown: Vec<_> = tapbacks
        .iter()
        .map(|item| (item.kind, item.emoji.as_deref(), item.part, item.from_me, item.sender.is_some()))
        .collect();
    assert_eq!(
        shown,
        [
            (TapbackKind::Love, None, 0, false, true),
            (TapbackKind::Emoji, Some("\u{1F525}"), 2, false, true),
            (TapbackKind::Question, None, 1, true, false)
        ]
    );
}

#[test]
fn a_group_event_is_told_the_way_it_happened() {
    use proto::GroupEvent as Raw;
    let who = Some("b".to_owned());
    let cases = [
        (Raw::Renamed { name: Some("Trip".into()) }, GroupEvent::Rename { title: "Trip".into() }),
        (Raw::Renamed { name: None }, GroupEvent::Rename { title: String::new() }),
        (Raw::Left, GroupEvent::Leave),
        (Raw::PhotoChanged, GroupEvent::Photo),
        (Raw::PhotoRemoved, GroupEvent::Photo),
        (Raw::Other, GroupEvent::Other),
    ];
    let event = |event| {
        mapped(&proto::Message { event: Some(event), parts: Vec::new(), ..fake::message("m", "a", "", 1) })
            .group_event
            .unwrap()
    };
    for (raw, shown) in cases {
        assert_eq!(event(raw), shown);
    }
    assert!(
        matches!(event(Raw::Added { who: who.clone() }), GroupEvent::Join { who: Some(who) } if who.address == "b")
    );
    assert!(matches!(event(Raw::Removed { who }), GroupEvent::Remove { who: Some(who) } if who.address == "b"));
}

#[test]
fn link_previews_and_app_cards_have_what_to_show() {
    let link = proto::LinkPreview {
        url: "https://example.com".into(),
        title: Some("Example".into()),
        summary: None,
        site: Some("example".into()),
        image: Some("file".into()),
    };
    let message = mapped(&proto::Message { link: Some(link), ..fake::message("m", "a", "https://example.com", 1) });
    let preview = message.url_preview.unwrap();
    assert_eq!(
        (preview.title.as_deref(), preview.site_name.as_deref(), preview.image_attachment_guid.as_deref()),
        (Some("Example"), Some("example"), Some("file"))
    );
    assert_eq!(message.balloon_bundle_id.as_deref(), Some("com.apple.messages.URLBalloonProvider"));
    let app = proto::AppCard {
        bundle: "com.example.poll".into(),
        name: Some("Polls".into()),
        text: Some("Lunch?".into()),
        url: None,
    };
    let message = mapped(&proto::Message { app: Some(app), parts: Vec::new(), ..fake::message("m", "a", "", 1) });
    assert_eq!((message.text.as_str(), message.balloon_bundle_id.as_deref()), ("Lunch?", Some("com.example.poll")));
}

fn located(name: &str, address: &str, latitude: Option<f64>) -> proto::Located {
    proto::Located {
        id: name.into(),
        name: name.into(),
        addresses: vec![address.into()],
        place: Some("Calle Inventada, 12".into()),
        at: Some(1000),
        point: latitude.map(|latitude| proto::Point { latitude, longitude: -15.4, accuracy: 100. }),
    }
}

#[tokio::test]
async fn find_my_comes_from_the_server_and_follows_who_moves() {
    let petrel = petrel().await;
    let app = App::open(&petrel).await;
    app.store.set_details_open(true);
    until("the question", || petrel.world.lock().count("GET locations") > 0).await;
    // The Mac has not read Find My yet.
    assert!(app.store.state().locations.is_empty());
    let tell = |latitude| {
        let people = vec![located("Ana", "+34612345678", Some(latitude)), located("Ben", "ben@example.com", None)];
        let locations = proto::Locations { people, read_at: Some(2000) };
        petrel.world.lock().say(&proto::Event { seq: None, body: EventBody::Locations { locations } });
    };
    for latitude in [28.1, 28.2] {
        tell(latitude);
        let shown = || app.store.state().locations.get("612345678").map(|friend| friend.latitude);
        until("the location", || shown() == Some(latitude)).await;
    }
    {
        let state = app.store.state();
        assert_eq!((state.find_my, state.locations.len()), (FindMyState::Ok, 1));
        let ana = &state.locations["612345678"];
        assert_eq!(
            (ana.label.as_deref(), ana.timestamp, ana.accuracy),
            (Some("Calle Inventada, 12"), 1000, Some(100.))
        );
    }
    let request = MapSnapshotRequest {
        latitude: 28.2,
        longitude: -15.4,
        width: 248,
        height: 160,
        scale: 2,
        dark: true,
        span: 1500,
    };
    let dir = temp_dir("petrel-map");
    for _ in 0..2 {
        let map = app.store.map_snapshot(&request, dir.as_path()).await.unwrap();
        assert_eq!(std::fs::read(map).unwrap(), b"\x89PNG map");
    }
    let world = petrel.world.lock();
    // The second one was in the folder.
    assert_eq!(world.count("GET map"), 1);
    let asked = world.requests.iter().find(|request| request.line() == "GET map").unwrap();
    assert_eq!((asked.query["latitude"].as_str(), asked.query["dark"].as_str()), ("28.2", "true"));
}

#[tokio::test]
async fn find_my_is_asked_for_once_the_owner_allows_it() {
    let petrel = petrel().await;
    {
        let mut world = petrel.world.lock();
        let find_my = world.info.features.iter_mut().find(|state| state.feature == proto::Feature::FindMy).unwrap();
        (find_my.available, find_my.reason) = (false, Some("allow it".into()));
        world.locations =
            proto::Locations { people: vec![located("Ana", "+34612345678", Some(28.1))], read_at: Some(2000) };
    }
    let app = App::open(&petrel).await;
    app.store.set_details_open(true);
    assert_eq!(app.store.state().off_message("Find My locations"), "Find My locations: allow it");
    assert_eq!((petrel.world.lock().count("GET locations"), app.store.state().find_my), (0, FindMyState::Off));
    let change = |available, reason| {
        let features = features(available, reason);
        petrel.world.lock().say(&proto::Event { seq: None, body: EventBody::Features { features } });
    };
    change(true, None);
    until("the location", || app.store.state().locations.contains_key("612345678")).await;
    change(false, Some("not any more"));
    until("the end of it", || app.store.state().find_my == FindMyState::Off).await;
    assert!(app.store.state().locations.is_empty());
}
