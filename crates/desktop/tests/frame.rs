//! The window's frame (sidebar, its search and pins, the conversation header, the details, the
//! composer, the empty and new message states) under the desktop presets, drawn by
//! GPUI headless on the demo data and written as PNGs to `$CARGO_TARGET_TMPDIR/frame/`. Runs on
//! macOS (Metal) and Linux (wgpu), where GPUI renders headless. nd reads `ND_PRESET` once per
//! process, so each look runs in a child process of its own.

use std::path::PathBuf;
use std::sync::Arc;

use messages_core::transport::ReactOptions;
use nd_backend_gpui::{GpuiBackend, GpuiChrome, GpuiHost};
use nd_gpui::gpui::{HeadlessAppContext, InputEvent, ScrollDelta, ScrollEvent, TouchPhase, point, px, size};
use nd_theme::{OsTheme, Preset, Scheme, ThemeRegistry};
use nd_ui::semantics::{MouseButton, PointerPhase, SyntheticInput};
use nd_ui::{Point, Rect, WindowId};

const FAMILY: &str = "iMessage;+;chat240119384759";
const ALEX: &str = "iMessage;-;+14155550134";

#[derive(Clone, Copy)]
enum Scene {
    /// Alex's conversation open.
    Chat,
    Family,
    Pending,
    /// Nothing selected.
    Empty,
    /// The new message screen.
    NewMessage,
    /// A draft in the field and the "+" menu open.
    PlusMenu,
    /// Alex's conversation with the details opened from the conversation's title.
    Details,
    /// Five pinned conversations, Alex's open among them and an unread one.
    Pins,
    /// A message's menu with the quick reactions on top.
    MessageMenu,
    /// The picker of every emoji, from that menu.
    EmojiPicker,
    /// A message pulled to the right to reply to it.
    Pull,
}

const ADWAITA_SCENES: [(&str, Scene, (f32, f32)); 6] = [
    ("split-chat", Scene::Chat, (600., 760.)),
    ("family", Scene::Family, (1120., 1000.)),
    ("paged-family", Scene::Family, (360., 700.)),
    ("paged-new", Scene::NewMessage, (360., 480.)),
    ("paged-details", Scene::Details, (400., 700.)),
    ("narrow-details", Scene::Details, (760., 620.)),
];

const SCENES: [(&str, Scene, (f32, f32)); 14] = [
    ("wide", Scene::Chat, messages::DEFAULT_SIZE),
    ("pending", Scene::Pending, (960., 760.)),
    ("narrow", Scene::Chat, (760., 620.)),
    ("paged-list", Scene::Empty, (400., 700.)),
    ("paged-chat", Scene::Chat, (400., 700.)),
    ("empty", Scene::Empty, messages::DEFAULT_SIZE),
    ("new", Scene::NewMessage, messages::DEFAULT_SIZE),
    ("plus", Scene::PlusMenu, messages::DEFAULT_SIZE),
    ("details", Scene::Details, messages::DEFAULT_SIZE),
    ("pins", Scene::Pins, messages::DEFAULT_SIZE),
    ("narrow-pins", Scene::Pins, (760., 620.)),
    ("message-menu", Scene::MessageMenu, messages::DEFAULT_SIZE),
    ("emoji-picker", Scene::EmojiPicker, messages::DEFAULT_SIZE),
    ("pull", Scene::Pull, messages::DEFAULT_SIZE),
];

/// Pinned on top of the demo's own pin. The store saves pins to the config file, which the
/// children keep under the target directory.
const PINS: [&str; 4] =
    [ALEX, "iMessage;+;chat881204957120", "iMessage;-;+14155550199", "iMessage;-;priya.natarajan@icloud.com"];

fn draw(cx: &mut HeadlessAppContext, host: &GpuiHost) {
    cx.run_until_parked();
    cx.update(|cx| {
        // No runtime connects `nd::system` here, so what `rt::spawn` hands back waits for this.
        host.update(cx, nd::system::run_pending);
        host.pump(cx);
        host.draw(cx);
    });
}

fn settle(cx: &mut HeadlessAppContext, host: &GpuiHost) {
    for _ in 0..6 {
        draw(cx, host);
    }
    cx.run_until_parked();
}

fn bounds(host: &GpuiHost, window: WindowId, id: &str) -> Option<Rect> {
    find_bounds(host, window, |at| at == id)
}

fn find_bounds(host: &GpuiHost, window: WindowId, is: impl Fn(&str) -> bool) -> Option<Rect> {
    host.read(|app| {
        let tree = app.semantic_window(window)?;
        let node = tree.root.iter().find(|n| n.test_id.as_deref().is_some_and(&is))?;
        node.bounds
    })
}

fn centre(host: &GpuiHost, window: WindowId, id: &str) -> Option<Point> {
    let b = bounds(host, window, id)?;
    Some(Point { x: b.origin.x + b.size.width / 2., y: b.origin.y + b.size.height / 2. })
}

fn click(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId, at: Point) {
    cx.update(|gcx| {
        host.update(gcx, |app| {
            for phase in [PointerPhase::Down, PointerPhase::Up] {
                let input = SyntheticInput::Pointer { phase, at, button: MouseButton::Left, click_count: 1 };
                app.synthesize(window, &input).expect("posted");
            }
        })
    });
    settle(cx, host);
}

fn right_click(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId, at: Point) {
    cx.update(|gcx| {
        host.update(gcx, |app| {
            for phase in [PointerPhase::Down, PointerPhase::Up] {
                let input = SyntheticInput::Pointer { phase, at, button: MouseButton::Right, click_count: 1 };
                app.synthesize(window, &input).expect("posted");
            }
        })
    });
    settle(cx, host);
}

fn press(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId, keys: &'static str) {
    for key in keys.split(' ') {
        let mut keystroke = nd_ui::Keystroke::parse(key).unwrap();
        if key.chars().count() == 1 {
            keystroke.key_char = Some(key.to_owned());
        }
        cx.update(|gcx| host.update(gcx, |app| app.synthesize(window, &SyntheticInput::Key(keystroke)).unwrap()));
        settle(cx, host);
    }
}

/// Two fingers on the trackpad, moved to the right by `dx` at `at`; they stay down.
fn drag_two_fingers(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId, at: Point, dx: f32) {
    two_fingers(cx, host, window, at, (0., 0.), TouchPhase::Started);
    for _ in 0..8 {
        two_fingers(cx, host, window, at, (dx / 8., 0.), TouchPhase::Moved);
    }
}

fn two_fingers(
    cx: &mut HeadlessAppContext,
    host: &GpuiHost,
    window: WindowId,
    at: Point,
    (dx, dy): (f32, f32),
    touch_phase: TouchPhase,
) {
    let event = ScrollEvent {
        position: point(px(at.x), px(at.y)),
        delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
        touch_phase,
        ..Default::default()
    };
    cx.update(|gcx| {
        host.window_handle(window)
            .unwrap()
            .update(gcx, |_, window, cx| window.dispatch_event(event.to_platform_input(), cx))
            .unwrap();
    });
    settle(cx, host);
}

/// The last message Alex sent: its guid, and a point on its bubble.
fn from_alex(host: &GpuiHost, window: WindowId) -> (String, Point) {
    host.read(|app| {
        let store = messages::bridge::store(app).unwrap();
        let state = store.state();
        let text =
            state.messages[ALEX].iter().rev().find(|m| !m.from_me && !m.text.is_empty() && m.attachments.is_empty());
        let guid = text.unwrap().guid.clone();
        let at = centre(host, window, &format!("bubble-{guid}-0")).expect("the bubble is laid out");
        (guid, at)
    })
}

/// Puts a reaction on Alex's last message, so the quick row has one that is used most.
fn react(cx: &mut HeadlessAppContext, host: &GpuiHost, guid: &str, glyph: &str) {
    let store = host.read(|app| messages::bridge::store(app).unwrap());
    let (kind, emoji) = messages_core::TapbackKind::for_emoji(glyph);
    messages::rt::handle().block_on(store.react(ALEX, guid, kind, ReactOptions { emoji, ..Default::default() }));
    refresh(cx, host);
}

/// The pump that carries store events to the views does not run headless.
fn refresh(cx: &mut HeadlessAppContext, host: &GpuiHost) {
    let event = messages_core::StoreEvent::Thread(ALEX.into());
    cx.update(|gcx| host.update(gcx, |app| messages::bridge::Bridge::deliver(app, Ok(event))));
    settle(cx, host);
}

/// Reacting through the menu, by pointer and by keys, taking the reaction back, and replying from
/// the menu and with two fingers.
fn react_and_reply() {
    let time = std::rc::Rc::new(std::cell::Cell::new(1000.));
    let text = nd_gpui::gpui_platform::current_platform(true).text_system();
    let mut cx =
        HeadlessAppContext::with_platform(text, Arc::new(()), nd_gpui::gpui_platform::current_headless_renderer);
    let cx = &mut cx;
    let mut window = None;
    let host = cx.update(|cx| {
        GpuiHost::builder().hooks(Display(time.clone())).quit_when_empty(false).start(cx, |app| {
            let backend = app.backend_as::<GpuiBackend>().unwrap().clone();
            app.set_global(nd::components::Chrome(GpuiChrome::new(backend)));
            window = Some(messages::open_demo_with(app, messages::DEFAULT_SIZE, Some(ALEX)).id());
        })
    });
    let (host, window) = (&host, window.unwrap());
    settle(cx, host);
    time.set(time.get() + 1.);
    refresh(cx, host);
    let store = host.read(|app| messages::bridge::store(app).unwrap());
    let (guid, bubble) = from_alex(host, window);
    let expect = |cx: &mut HeadlessAppContext, glyph: Option<&str>| {
        let mine = || {
            let state = store.state();
            let message = state.find_message(ALEX, &guid).unwrap();
            messages::reactions::mine(message, 0)
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while mine().as_deref() != glyph {
            assert!(std::time::Instant::now() < deadline, "{:?}, not {glyph:?}", mine());
            draw(cx, host);
        }
        // The request that put it there is counted once the server has answered.
        std::thread::sleep(std::time::Duration::from_millis(200));
        refresh(cx, host);
        assert!(centre(host, window, "message-popup").is_none(), "picking closes the menu");
    };
    let quick = || {
        host.read(|app| {
            let tree = app.semantic_window(window).unwrap();
            let ids = tree.root.iter().filter_map(|n| n.test_id.as_ref()).filter(|id| id.starts_with("tapback-"));
            ids.map(|id| id.to_string()).collect::<Vec<_>>()
        })
    };
    let named = ["love", "like", "dislike", "laugh", "emphasize", "question", "more"].map(|id| format!("tapback-{id}"));

    right_click(cx, host, window, bubble);
    assert_eq!(quick(), named);
    let laugh = centre(host, window, "tapback-laugh").unwrap();
    click(cx, host, window, laugh);
    expect(cx, Some("\u{1F602}"));
    right_click(cx, host, window, bubble);
    assert_eq!(quick()[0], "tapback-laugh", "what is used most comes first");
    let laugh = centre(host, window, "tapback-laugh").unwrap();
    click(cx, host, window, laugh);
    expect(cx, None);

    // The keys: to the button for the rest, a search, and Return takes the first match.
    let node = |id: &str| {
        host.read(|app| {
            let tree = app.semantic_window(window).unwrap();
            tree.root.iter().find(|n| n.test_id.as_deref() == Some(id)).cloned()
        })
    };
    let focused = || {
        host.read(|app| {
            let tree = app.semantic_window(window).unwrap();
            tree.root.iter().find(|n| n.focused).and_then(|n| n.test_id.as_ref()).map(|id| id.to_string())
        })
        .unwrap_or_default()
    };
    right_click(cx, host, window, bubble);
    press(cx, host, window, "left");
    assert_eq!(focused(), "tapback-more", "the keys move the focus itself");
    press(cx, host, window, "enter");
    assert!(centre(host, window, "emoji-search").is_some(), "more opens the picker");
    press(cx, host, window, "f i r e enter");
    expect(cx, Some("\u{1F525}"));
    right_click(cx, host, window, bubble);
    let fire = node("tapback-\u{1F525}").expect("the reaction of mine is in the quick row");
    assert_eq!((fire.checked, node("tapback-love").unwrap().checked), (Some(true), Some(false)));
    let menu_down = ["tapback-laugh", "menu-reactions", "menu-reply"];
    for id in menu_down {
        press(cx, host, window, "down");
        assert_eq!(focused(), id);
    }
    press(cx, host, window, "escape");
    assert!(centre(host, window, "message-popup").is_none());

    // Every part of the picker is reached by Tab, and what is reached has the focus.
    right_click(cx, host, window, bubble);
    press(cx, host, window, "left enter");
    let adwaita = std::env::var("ND_PRESET").unwrap() == "adwaita";
    let (tab, other) = ("emoji-tab-0", "emoji-tab-1");
    let grid = node("emoji-grid")
        .unwrap()
        .iter()
        .filter_map(|n| n.test_id.as_ref())
        .find(|id| *id != "emoji-grid")
        .unwrap()
        .to_string();
    let order = if adwaita { [grid.as_str(), tab, "emoji-search"] } else { [tab, grid.as_str(), "emoji-search"] };
    for id in order {
        press(cx, host, window, "tab");
        assert_eq!(focused(), id);
    }
    for id in order.iter().rev().skip(1).chain(["emoji-search"].iter()) {
        press(cx, host, window, "shift-tab");
        assert_eq!(focused(), *id);
    }
    press(cx, host, window, if adwaita { "shift-tab" } else { "tab" });
    assert_eq!((focused().as_str(), node(tab).unwrap().selected), (tab, Some(true)));
    press(cx, host, window, "right");
    assert_eq!(
        (focused().as_str(), node(tab).unwrap().selected, node(other).unwrap().selected),
        (other, Some(false), Some(true))
    );
    // Far enough down for the cell to be drawn only once the grid has scrolled to it.
    press(cx, host, window, if adwaita { "shift-tab" } else { "tab" });
    press(cx, host, window, "down down down down down down down down down down down down right");
    let far = node(&focused()).expect("a cell out of view takes the focus once it is there");
    let (cell, body) = (far.bounds.unwrap(), bounds(host, window, "emoji-grid").unwrap());
    assert!(
        cell.origin.y >= body.origin.y - 1.
            && cell.origin.y + cell.size.height <= body.origin.y + body.size.height + 1.,
        "{cell:?} in {body:?}"
    );
    let glyph = far.test_id.unwrap().trim_start_matches("emoji-").to_owned();
    press(cx, host, window, "space");
    expect(cx, Some(&glyph));

    // A space belongs to the search, and Down goes from it to the first match.
    right_click(cx, host, window, bubble);
    press(cx, host, window, "left enter");
    press(cx, host, window, "u p space t h u m b s down");
    assert_eq!(focused(), "emoji-\u{1F44D}");
    press(cx, host, window, "up");
    assert_eq!(focused(), "emoji-search");
    press(cx, host, window, "escape");

    // An open menu does what it shows, whatever has changed under it.
    let like = |cx: &mut HeadlessAppContext| react(cx, host, &guid, "\u{1F44D}");
    right_click(cx, host, window, bubble);
    assert_eq!(node("tapback-like").unwrap().checked, Some(false));
    let at = centre(host, window, "tapback-like").unwrap();
    like(cx);
    click(cx, host, window, at);
    expect(cx, Some("\u{1F44D}"));

    // It closes with the message it is about.
    right_click(cx, host, window, bubble);
    let sent = (**store.state().find_message(ALEX, &guid).unwrap()).clone();
    let unsent = messages_core::Message { date_retracted: Some(messages::ui::now_ms()), ..sent.clone() };
    let becomes = |cx: &mut HeadlessAppContext, message| {
        store.apply_message(message, messages_core::store::Arrival::CatchUp);
        refresh(cx, host);
        time.set(time.get() + 1.);
        settle(cx, host);
    };
    becomes(cx, unsent);
    assert!(centre(host, window, "message-popup").is_none(), "an unsent message takes no reaction");
    becomes(cx, sent);

    // A double click brings the reactions alone, a picture's menu its own commands under them.
    for _ in 0..2 {
        click(cx, host, window, bubble);
    }
    assert_eq!(quick().len(), 7);
    assert!(centre(host, window, "menu-reply").is_none());
    press(cx, host, window, "escape");
    let video = centre(host, window, "att-demo-video-1").unwrap();
    right_click(cx, host, window, video);
    assert_eq!(quick().len(), 7);
    for id in ["menu-reply", "menu-open", "menu-save-as", "menu-copy"] {
        assert!(centre(host, window, id).is_some(), "{id}");
    }
    let menu = bounds(host, window, "message-popup").unwrap().origin;
    assert!((menu.x - video.x).abs() < 8. && menu.y < video.y + 8., "{menu:?} for a click at {video:?}");
    press(cx, host, window, "escape");

    let replying = || store.state().replying_to.get(ALEX).cloned();
    for by_keys in [false, true] {
        right_click(cx, host, window, bubble);
        let reply = centre(host, window, "menu-reply").unwrap();
        if by_keys {
            while focused() != "menu-reply" {
                press(cx, host, window, "down");
            }
            press(cx, host, window, "enter");
        } else {
            click(cx, host, window, reply);
        }
        assert_eq!(replying().as_deref(), Some(guid.as_str()), "by keys: {by_keys}");
        let mut events = store.events();
        store.set_replying_to(ALEX, None);
        while let Ok(event) = events.try_recv() {
            cx.update(|gcx| host.update(gcx, |app| messages::bridge::Bridge::deliver(app, Ok(event))));
        }
        time.set(time.get() + 1.);
        settle(cx, host);
        assert_eq!(from_alex(host, window).1, bubble, "the conversation is back where it was, by keys: {by_keys}");
    }

    // Where the bubble's fill starts in the picture: its reported bounds leave the pull out.
    let left = |cx: &mut HeadlessAppContext| {
        let image = cx.capture_screenshot(host.window_handle(window).unwrap()).unwrap();
        let scale = image.width() as f32 / messages::DEFAULT_SIZE.0;
        let from = (bounds(host, window, "thread").unwrap().origin.x + 4.) * scale;
        let at = |x: u32| image.get_pixel(x, (bubble.y * scale) as u32).0;
        let start = (from as u32..image.width()).find(|x| at(*x) != at(from as u32)).unwrap();
        (start as f32 / scale).round()
    };
    // The conversation has faded in by now.
    time.set(time.get() + 1.);
    settle(cx, host);
    let rest = left(cx);
    // Longer than nd takes a lift for a fling after the last move.
    let hold = || std::thread::sleep(std::time::Duration::from_millis(60));
    drag_two_fingers(cx, host, window, bubble, 40.);
    assert_eq!(left(cx), rest + 40., "the message follows the fingers");
    hold();
    two_fingers(cx, host, window, bubble, (0., 0.), TouchPhase::Ended);
    assert_eq!(replying(), None, "too short a swipe does not reply");
    let spring_back = |cx: &mut HeadlessAppContext| {
        time.set(time.get() + 0.05);
        settle(cx, host);
        let part = left(cx);
        time.set(time.get() + 2.);
        settle(cx, host);
        assert_eq!(left(cx), rest);
        part
    };
    let part = spring_back(cx);
    assert!(part > rest && part < rest + 40., "it springs back: {part} from {rest}");
    drag_two_fingers(cx, host, window, bubble, -90.);
    assert_eq!(left(cx), rest, "nothing is to the left");
    hold();
    two_fingers(cx, host, window, bubble, (0., 0.), TouchPhase::Ended);
    assert_eq!(replying(), None);
    drag_two_fingers(cx, host, window, bubble, 240.);
    two_fingers(cx, host, window, bubble, (0., 0.), TouchPhase::Cancelled);
    assert_eq!(replying(), None, "an interrupted swipe does not reply, however long");
    spring_back(cx);
    drag_two_fingers(cx, host, window, bubble, 240.);
    hold();
    two_fingers(cx, host, window, bubble, (0., 0.), TouchPhase::Ended);
    assert_eq!(replying().as_deref(), Some(guid.as_str()));
    spring_back(cx);

    store.set_replying_to(ALEX, None);
    two_fingers(cx, host, window, bubble, (0., 0.), TouchPhase::Started);
    for _ in 0..4 {
        two_fingers(cx, host, window, bubble, (20., -40.), TouchPhase::Moved);
    }
    assert_eq!(left(cx), rest, "a scroll that drifts sideways stays a scroll");
    two_fingers(cx, host, window, bubble, (0., 0.), TouchPhase::Ended);
    assert_eq!(replying(), None);
}

fn resize(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId, width: f32) {
    cx.update(|gcx| {
        host.window_handle(window)
            .unwrap()
            .update(gcx, |_, window, cx| {
                window.resize(size(px(width), window.viewport_size().height));
                window.bounds_changed(cx);
            })
            .unwrap();
    });
    settle(cx, host);
}

fn resize_family(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId) {
    let photo_width = || bounds(host, window, "img-demo-att-1").unwrap().size.width;
    resize(cx, host, window, 599.);
    assert!(centre(host, window, "back").is_some());
    assert_eq!(photo_width(), 320.);
    resize(cx, host, window, 600.);
    assert!(centre(host, window, "back").is_none());
    assert!(centre(host, window, "chat-chat240119384759").is_some());
    assert!(photo_width() <= 226., "the sidebar leaves room for the photo and sender");
    resize(cx, host, window, 700.);
    assert_eq!(photo_width(), 320.);
    click(cx, host, window, centre(host, window, "thread-identity").unwrap());
    assert!(photo_width() <= 294., "the photo fits beside details");
    assert!(centre(host, window, "details-close").is_some());
    resize(cx, host, window, 699.);
    assert!(centre(host, window, "thread-identity").is_none());
    assert!(centre(host, window, "details-close").is_none());
    assert!(centre(host, window, "back").is_some());
    resize(cx, host, window, 700.);
    assert!(centre(host, window, "thread-identity").is_some());
    assert!(centre(host, window, "details-close").is_some());
}

/// The corners of the bubble that ends a run are clear just above its bottom edge, where a tail
/// would be.
fn no_tail_at_the_end_of_a_run(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId, width: f32) {
    let bubble = host.read(|app| {
        let tree = app.semantic_window(window).unwrap();
        let mut bubbles = tree.root.iter().filter(|n| n.test_id.as_deref().is_some_and(|id| id.starts_with("bubble-")));
        let last = bubbles.find(|n| n.name.contains("the layout is broken")).expect("the last bubble I sent");
        last.bounds.unwrap()
    });
    let image = cx.capture_screenshot(host.window_handle(window).unwrap()).unwrap();
    let scale = image.width() as f32 / width;
    let bottom = bubble.origin.y + bubble.size.height;
    let at = |x: f32, y: f32| image.get_pixel((x * scale) as u32, (y * scale) as u32).0;
    let (left, right) = (bubble.origin.x, bubble.origin.x + bubble.size.width);
    let (behind, fill) = (at(left - 3., bottom - 1.), at(left + 5., bubble.origin.y + bubble.size.height / 2.));
    let apart = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).map(|(a, b)| a.abs_diff(b) as u32).sum::<u32>();
    assert!(apart(fill, behind) > 20, "{fill:?} on {behind:?}");
    for inset in 1..9 {
        for x in [left + inset as f32, right - inset as f32] {
            let pixel = at(x, bottom - 1.);
            assert!(apart(pixel, behind) * 2 < apart(fill, behind), "a tail {inset} in from the corner of {bubble:?}");
        }
    }
}

fn sync_photo(cx: &mut HeadlessAppContext, host: &GpuiHost, message: messages_core::Message) {
    cx.update(|gcx| {
        host.update(gcx, |app| {
            let store = messages::bridge::store(app).unwrap();
            let mut events = store.events();
            store.apply_message(message, messages_core::store::Arrival::CatchUp);
            let event = events.try_recv().unwrap();
            assert!(matches!(event, messages_core::StoreEvent::Message { .. }));
            messages::bridge::Bridge::deliver(app, Ok(event));
        });
    });
    settle(cx, host);
}

struct Display(std::rc::Rc<std::cell::Cell<f64>>);

impl nd_backend_gpui::OsHooks for Display {
    fn frame_time(&self, _: &nd_backend_gpui::FrameRequest, _: &nd_gpui::gpui::Window) -> Option<nd_ui::FrameTime> {
        Some(nd_ui::FrameTime { target: self.0.get(), ..Default::default() })
    }

    fn reduce_motion(&self) -> Option<bool> {
        Some(false)
    }
}

fn sidebar_selection() {
    let time = std::rc::Rc::new(std::cell::Cell::new(1000.));
    let text = nd_gpui::gpui_platform::current_platform(true).text_system();
    let mut cx =
        HeadlessAppContext::with_platform(text, Arc::new(()), nd_gpui::gpui_platform::current_headless_renderer);
    let mut window = None;
    let host = cx.update(|cx| {
        GpuiHost::builder().hooks(Display(time.clone())).quit_when_empty(false).start(cx, |app| {
            let backend = app.backend_as::<GpuiBackend>().unwrap().clone();
            app.set_global(nd::components::Chrome(GpuiChrome::new(backend)));
            window = Some(messages::open_demo(app).id());
        })
    });
    let window = window.unwrap();
    settle(&mut cx, &host);
    let alex = centre(&host, window, "chat-+14155550134").unwrap();
    let family = centre(&host, window, "chat-chat240119384759").unwrap();
    let x = bounds(&host, window, "chats").unwrap().origin.x as u32 + 10;
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).parent().unwrap().join("gnome-shots/selection-motion");
    std::fs::create_dir_all(&dir).unwrap();
    let shot = |cx: &mut HeadlessAppContext, t: f64, name: &str| {
        time.set(1000. + t);
        settle(cx, &host);
        let image = cx.capture_screenshot(host.window_handle(window).unwrap()).unwrap();
        image.save(dir.join(format!("chats-{name}.png"))).unwrap();
        image
    };
    let store = host.read(|app| messages::bridge::store(app).unwrap());
    let start = shot(&mut cx, 1., "start");
    let scale = start.width() / messages::DEFAULT_SIZE.0 as u32;
    let x = x * scale;
    let ink = *start.get_pixel(x, alex.y as u32 * scale);
    let between = ((alex.y + family.y) / 2.) as u32 * scale;
    assert_ne!(*start.get_pixel(x, between), ink);
    click(&mut cx, &host, window, family);
    let wait_for = |cx: &mut HeadlessAppContext, chat: &str| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while store.state().selected_chat.as_deref() != Some(chat) {
            assert!(std::time::Instant::now() < deadline, "did not open {chat}");
            draw(cx, &host);
        }
    };
    wait_for(&mut cx, FAMILY);
    let deliver = |cx: &mut HeadlessAppContext, event| {
        cx.update(|gcx| host.update(gcx, |app| messages::bridge::Bridge::deliver(app, Ok(event))));
        settle(cx, &host);
    };
    deliver(&mut cx, messages_core::StoreEvent::Selection);
    let mid = shot(&mut cx, 1.034, "mid");
    let end = shot(&mut cx, 2., "end");
    assert_eq!(*mid.get_pixel(x, between), ink);
    assert_ne!(*end.get_pixel(x, between), ink);
    assert_eq!(*end.get_pixel(x, family.y as u32 * scale), ink);

    let incoming = messages_core::Message {
        guid: "demo-reorder".into(),
        chat_guid: FAMILY.into(),
        text: "On the way".into(),
        date: messages::ui::now_ms(),
        ..Default::default()
    };
    store.apply_message(incoming, messages_core::store::Arrival::Socket);
    deliver(&mut cx, messages_core::StoreEvent::ChatList);
    let moved = centre(&host, window, "chat-chat240119384759").unwrap();
    assert_eq!(moved.y, alex.y);
    let mid = shot(&mut cx, 2.034, "reorder");
    assert_eq!(*mid.get_pixel(x, between), ink);
    let end = shot(&mut cx, 3., "reordered");
    assert_eq!(*end.get_pixel(x, moved.y as u32 * scale), ink);
    assert_ne!(*end.get_pixel(x, between), ink);

    cx.update(|gcx| host.update(gcx, |app| assert!(app.focus_id(window, "chats"))));
    settle(&mut cx, &host);
    let down = SyntheticInput::Key(nd_ui::Keystroke::parse("down").unwrap());
    cx.update(|gcx| host.update(gcx, |app| app.synthesize(window, &down).unwrap()));
    wait_for(&mut cx, ALEX);
    deliver(&mut cx, messages_core::StoreEvent::Selection);
    let next = centre(&host, window, "chat-+14155550134").unwrap();
    let between = ((moved.y + next.y) / 2.) as u32 * scale;
    let mid = shot(&mut cx, 3.034, "key");
    assert_eq!(*mid.get_pixel(x, between), ink);
    let end = shot(&mut cx, 4., "keyboard");
    assert_eq!(*end.get_pixel(x, next.y as u32 * scale), ink);
    assert_ne!(*end.get_pixel(x, between), ink);

    store.toggle_pin(ALEX);
    deliver(&mut cx, messages_core::StoreEvent::ChatList);
    let pin = bounds(&host, window, &format!("pinned-{ALEX}")).unwrap();
    let end = shot(&mut cx, 5., "pinned");
    let y = (pin.origin.y + 12.) as u32 * scale;
    let tile = end.get_pixel((pin.origin.x + 5.) as u32 * scale, y);
    assert_ne!(tile, end.get_pixel((pin.origin.x + pin.size.width + 2.) as u32 * scale, y));
}

fn main() {
    if std::env::args().any(|a| a == "--list") {
        println!("frame: test");
        return;
    }
    if nd_gpui::gpui_platform::current_headless_renderer().ok().flatten().is_none() {
        println!("skipped: no headless renderer here");
        return;
    }
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("frame");
    std::fs::create_dir_all(&dir).unwrap();
    let Some(preset) = Preset::forced() else {
        let presets = std::env::var("FRAME_PRESETS").unwrap_or_else(|_| "fluent,adwaita".to_owned());
        for name in presets.split(',').filter(|n| !n.is_empty()) {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .env("ND_PRESET", name)
                .env("XDG_CONFIG_HOME", dir.join("config"))
                .status()
                .unwrap();
            assert!(status.success(), "the {name} captures failed");
        }
        return;
    };
    react_and_reply();
    if preset == Preset::Adwaita {
        sidebar_selection();
    }
    for scheme in [Scheme::Light, Scheme::Dark] {
        let wanted = std::env::var("FRAME_SCENES").unwrap_or_default();
        for (label, scene, size) in SCENES
            .into_iter()
            .chain(ADWAITA_SCENES.into_iter().filter(|_| preset == Preset::Adwaita))
            .filter(|(label, ..)| wanted.is_empty() || wanted.split(',').any(|name| name == *label))
        {
            let text = nd_gpui::gpui_platform::current_platform(true).text_system();
            let mut cx = HeadlessAppContext::with_platform(
                text,
                Arc::new(()),
                nd_gpui::gpui_platform::current_headless_renderer,
            );
            let chat = match scene {
                Scene::Empty => None,
                Scene::Family | Scene::Pending => Some(FAMILY),
                _ => Some(ALEX),
            };
            let mut window = None;
            let host = cx.update(|cx| {
                GpuiHost::builder().quit_when_empty(false).start(cx, |app| {
                    // The runtime installs the drawn menus and alerts; a bare host has none.
                    let backend = app.backend_as::<GpuiBackend>().expect("GPUI backend").clone();
                    app.set_global(nd::components::Chrome(GpuiChrome::new(backend)));
                    window = Some(messages::open_demo_with(app, size, chat).id());
                })
            });
            let mut registry = ThemeRegistry::new(preset);
            // Animations off, so every capture shows where an entrance or a fade lands.
            let mut os = OsTheme { scheme: Some(scheme), ..registry.os().clone() };
            os.metrics.reduce_motion = Some(true);
            registry.set_os(os);
            // The app reads its own registry (`cx.theme()`), the backend draws from its copy.
            cx.update(|gcx| host.update(gcx, |app| nd::theme::update_registry(app, |r| *r = registry.clone())));
            let theme = registry.window_theme(window.unwrap());
            let tile = if preset == Preset::MacOs { theme.accent_fill } else { theme.hover(theme.surface.sidebar) };
            let accent = theme.accent;
            host.backend().set_theme(registry);
            cx.update(|gcx| host.update(gcx, |app| app.set_reduce_motion(true)));
            settle(&mut cx, &host);
            let window = window.expect("the window opened");
            let mut resolved = None;
            match scene {
                Scene::Pending => {
                    let mut photo = host.read(|app| {
                        let store = messages::bridge::store(app).unwrap();
                        let state = store.state();
                        let row = state.messages[FAMILY].iter().find(|m| !m.attachments.is_empty()).unwrap();
                        (**row).clone()
                    });
                    photo.text.clear();
                    let mut pending = photo.clone();
                    pending.attachments.clear();
                    pending.attachment_pending = true;
                    sync_photo(&mut cx, &host, pending);
                    resolved = Some(photo);
                }
                Scene::Chat | Scene::Family | Scene::Empty => {}
                Scene::Pins => {
                    cx.update(|gcx| {
                        host.update(gcx, |app| {
                            let store = messages::bridge::store(app).expect("the demo store");
                            for guid in PINS {
                                store.toggle_pin(guid);
                            }
                            // The pump that carries store events to the views does not run
                            // headless; hand the list change over directly.
                            messages::bridge::Bridge::deliver(app, Ok(messages_core::store::StoreEvent::ChatList));
                        })
                    });
                    settle(&mut cx, &host);
                    let pin = bounds(&host, window, &format!("pinned-{ALEX}")).expect("Alex is pinned");
                    let image = cx.capture_screenshot(host.window_handle(window).unwrap()).unwrap();
                    let scale = image.width() as f32 / size.0;
                    let check = |x: f32, y: f32, color: nd_gpui::gpui::Hsla| {
                        let expected = color.to_rgb();
                        let x = ((pin.origin.x + x) * scale) as u32;
                        let y = ((pin.origin.y + y) * scale) as u32;
                        let [r, g, b, _] = image.get_pixel(x, y).0;
                        for (value, channel) in [(r, expected.r), (g, expected.g), (b, expected.b)] {
                            assert!(
                                (f32::from(value) - channel * 255.).abs() < 3.,
                                "{preset:?} at {x},{y}: {r},{g},{b} vs {expected:?}"
                            );
                        }
                    };
                    check(1.5, pin.size.height / 2., tile);
                    if preset == Preset::Fluent {
                        check(pin.size.width / 2., pin.size.height - 3.5, accent);
                    }
                }
                Scene::NewMessage => {
                    cx.update(|gcx| {
                        host.update(gcx, |app| messages::root::with_root(app, |root, cx| root.start_new_chat(cx)))
                    });
                    settle(&mut cx, &host);
                }
                Scene::PlusMenu => {
                    let at = centre(&host, window, "composer.attach").expect("the plus button is laid out");
                    click(&mut cx, &host, window, at);
                    assert!(host.backend().menu_open(window), "the plus opened its menu");
                }
                Scene::MessageMenu | Scene::EmojiPicker => {
                    let (guid, at) = from_alex(&host, window);
                    react(&mut cx, &host, &guid, "\u{1F525}");
                    right_click(&mut cx, &host, window, at);
                    if matches!(scene, Scene::EmojiPicker) {
                        let more = centre(&host, window, "tapback-more").expect("the button for the rest");
                        click(&mut cx, &host, window, more);
                        let animals = centre(&host, window, "emoji-tab-3").expect("the tabs are laid out");
                        click(&mut cx, &host, window, animals);
                    }
                }
                Scene::Pull => {
                    let (_, at) = from_alex(&host, window);
                    drag_two_fingers(&mut cx, &host, window, at, 80.);
                }
                Scene::Details => {
                    let title = if preset == Preset::MacOs { "chat-title" } else { "thread-identity" };
                    let at = centre(&host, window, title).expect("the title is laid out");
                    click(&mut cx, &host, window, at);
                    assert!(centre(&host, window, "details-panel").is_some(), "the title opened the details");
                }
            }
            if preset == Preset::Adwaita && label == "paged-list" {
                assert!(centre(&host, window, "chat-+14155550134").is_some(), "the list fills the window");
                let row = bounds(&host, window, "chat-+14155550134").expect("the row is laid out");
                let pinned = find_bounds(&host, window, |id| id.starts_with("pinned-") && !id.ends_with(".title"));
                let pinned = pinned.expect("the pinned conversation is laid out");
                let sides = |b: Rect| (b.origin.x, b.origin.x + b.size.width);
                assert_eq!(sides(row), (6., 394.), "a row's highlight stands off the window's sides");
                assert_eq!(sides(pinned), sides(row), "a pinned conversation's highlight lines up with a row's");
            }
            // Reduced motion still fades a page in: wait it out so the capture shows where it lands.
            // The video poster comes from ffmpeg on tokio, then decodes on the image workers.
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                // GPUI's own animations, a Windows popover's entrance, go by its clock.
                cx.advance_clock(std::time::Duration::from_millis(100));
                draw(&mut cx, &host);
            }
            let capture = host.job(|app| app.capture(window)).expect("capture");
            let prefix = format!("{}-{}", format!("{preset:?}").to_lowercase(), scheme_name(scheme));
            let name = format!("{prefix}-{label}.png");
            let out = dir.join(name);
            std::fs::write(&out, &capture.png).unwrap();
            println!("screenshot {}", out.display());
            if let Some(photo) = resolved {
                let pending = format!("pending-{}", photo.guid);
                let before = bounds(&host, window, &pending).expect("pending attachment");
                sync_photo(&mut cx, &host, photo);
                assert!(centre(&host, window, &pending).is_none());
                let after = bounds(&host, window, "att-demo-att-1").expect("resolved photo");
                assert_eq!(before, after, "sync keeps the attachment in place");
                assert!(centre(&host, window, "img-demo-att-1").is_some());
                let capture = host.job(|app| app.capture(window)).expect("resolved photo");
                std::fs::write(dir.join(format!("{prefix}-resolved.png")), &capture.png).unwrap();
            }
            if label == "split-chat" {
                no_tail_at_the_end_of_a_run(&mut cx, &host, window, size.0);
                let video = bounds(&host, window, "att-demo-video-1").unwrap();
                assert!((260.0..=262.0).contains(&video.size.width), "initial video width: {video:?}");
            }
            if label == "family" {
                resize_family(&mut cx, &host, window);
            }
            if label == "paged-details" {
                let back = centre(&host, window, "back").expect("details has a back button");
                click(&mut cx, &host, window, back);
                assert!(centre(&host, window, "thread-identity").is_some(), "back returns to the conversation");
            }
        }
    }
}

fn scheme_name(scheme: Scheme) -> &'static str {
    if scheme == Scheme::Dark { "dark" } else { "light" }
}
