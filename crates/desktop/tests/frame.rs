//! The window's frame (sidebar, its search and pins, the conversation header, the details, the
//! composer, the empty and new message states) under the desktop presets, drawn by
//! GPUI headless on the demo data and written as PNGs to `$CARGO_TARGET_TMPDIR/frame/`. Runs on
//! macOS (Metal) and Linux (wgpu), where GPUI renders headless. nd reads `ND_PRESET` once per
//! process, so each look runs in a child process of its own.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use messages_core::transport::{ConnectionStatus, ReactOptions};
use nd_backend_gpui::{GpuiBackend, GpuiChrome, GpuiHost};
use nd_gpui::gpui::{
    ExternalPaths, FileDropEvent, HeadlessAppContext, InputEvent, KeyDownEvent, KeyUpEvent, Modifiers, PlatformInput,
    ScrollDelta, ScrollEvent, TouchPhase, point, px, size,
};
use nd_theme::{OsTheme, Preset, Scheme, ThemeRegistry};
use nd_ui::semantics::{MouseButton, PointerPhase, SyntheticInput};
use nd_ui::{Point, Rect, WindowId};

const FAMILY: &str = "iMessage;+;chat240119384759";
const ALEX: &str = "iMessage;-;+14155550134";
const NADIA: &str = "iMessage;-;+34612345678";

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

fn double_click(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId, at: Point) {
    post_double_click(cx, host, window, at);
    settle(cx, host);
}

fn post_double_click(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId, at: Point) {
    // Both at once: frames in between can take longer than a double click may.
    cx.update(|gcx| {
        host.update(gcx, |app| {
            for phase in [PointerPhase::Down, PointerPhase::Up, PointerPhase::Down, PointerPhase::Up] {
                let input = SyntheticInput::Pointer { phase, at, button: MouseButton::Left, click_count: 1 };
                app.synthesize(window, &input).expect("posted");
            }
        })
    });
}

fn open_menu(host: &GpuiHost, window: WindowId) -> Option<nd_ui::SemanticNode> {
    host.read(|app| app.semantic_window(window)?.root.children.iter().find(|n| n.kind == "Menu").cloned())
}

/// The names of what the open menu holds, its row of buttons first, and which of them are on.
fn menu(host: &GpuiHost, window: WindowId) -> Vec<(String, Option<bool>)> {
    let items = open_menu(host, window).map(|menu| menu.children).unwrap_or_default();
    items.into_iter().map(|item| (item.name.to_string(), item.checked)).collect()
}

/// The centre of the item called `name` in the open menu.
fn menu_item(host: &GpuiHost, window: WindowId, name: &str) -> Point {
    let item = open_menu(host, window).and_then(|menu| menu.children.into_iter().find(|item| item.name == name));
    let at = item.and_then(|item| item.bounds);
    let at = at.unwrap_or_else(|| panic!("no {name} in {:?}", menu(host, window)));
    Point { x: at.origin.x + at.size.width / 2., y: at.origin.y + at.size.height / 2. }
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

/// Return held down: its repeats come faster than frames may.
fn hold_return(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId) {
    cx.update(|gcx| {
        host.update(gcx, |app| {
            for _ in 0..3 {
                let enter = nd_ui::Keystroke::parse("enter").unwrap();
                app.synthesize(window, &SyntheticInput::Key(enter)).expect("posted");
            }
        })
    });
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

/// The last message Alex sent: its guid, and a point on its bubble once that is laid out.
fn from_alex(cx: &mut HeadlessAppContext, host: &GpuiHost, window: WindowId) -> (String, Point) {
    let guid = host.read(|app| {
        let store = messages::bridge::store(app).unwrap();
        let state = store.state();
        let text =
            state.messages[ALEX].iter().rev().find(|m| !m.from_me && !m.text.is_empty() && m.attachments.is_empty());
        text.unwrap().guid.clone()
    });
    let id = format!("bubble-{guid}-0");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let Some(at) = centre(host, window, &id) {
            return (guid, at);
        }
        assert!(std::time::Instant::now() < deadline, "{id} is not laid out: {}", thread_now(host, window));
        draw(cx, host);
    }
}

/// The bubbles laid out, and where each list is scrolled to: its first and last row on screen.
fn thread_now(host: &GpuiHost, window: WindowId) -> String {
    let bubbles: Vec<String> = host.read(|app| {
        let tree = app.semantic_window(window);
        let ids = tree.iter().flat_map(|tree| tree.root.iter()).filter_map(|n| Some((n.test_id.clone()?, n.bounds)));
        ids.filter(|(id, _)| id.starts_with("bubble-")).map(|(id, at)| format!("{id} at {at:?}")).collect()
    });
    let backend = host.backend();
    let lists: Vec<String> = backend
        .lists()
        .into_iter()
        .filter_map(|list| {
            let (view, rows) = backend.painted_rows(list)?;
            let top = |at: &Rect| at.origin.y - view.origin.y;
            let ends = rows.first().zip(rows.last()).map(|((a, from), (b, to))| (*a, top(from), *b, top(to)));
            Some(format!("{list:?} {} high shows rows {ends:?} from its top", view.size.height))
        })
        .collect();
    format!("bubbles {bubbles:?}, lists {lists:?}")
}

/// Puts a reaction on Alex's last message, so the quick row has one that is used most.
fn react(cx: &mut HeadlessAppContext, host: &GpuiHost, guid: &str, glyph: &str) {
    let store = host.read(|app| messages::bridge::store(app).unwrap());
    let (kind, emoji) = messages_core::TapbackKind::for_emoji(glyph);
    messages::rt::handle().block_on(store.react(ALEX, guid, kind, ReactOptions { emoji, ..Default::default() }));
    refresh(cx, host);
}

/// The preview window, once there is one.
fn preview(host: &GpuiHost, window: WindowId) -> Option<WindowId> {
    host.read(|app| app.window_ids().find(|id| *id != window))
}

/// The middle of `id` in the conversation, if the last frame drew the row it is in. The tree keeps
/// the rows that left the view, with the bounds they had last.
fn drawn(host: &GpuiHost, window: WindowId, id: &str) -> Option<Point> {
    host.read(|app| {
        let tree = app.semantic_window(window)?;
        let thread = tree.root.iter().find(|n| n.test_id.as_deref() == Some("thread"))?;
        let backend = host.backend();
        let (_, rows) = backend.painted_rows(thread.id)?;
        let (row, target) = thread
            .children
            .iter()
            .find_map(|row| Some((row, row.iter().find(|n| n.test_id.as_deref() == Some(id))?)))?;
        let at = backend.bounds(row.id)?;
        // A row that left can have the bounds of one that shows, and then neither is told apart.
        let alone = thread.children.iter().filter(|n| backend.bounds(n.id) == Some(at)).count() == 1;
        let b = target.bounds.filter(|_| alone && rows.iter().any(|(_, painted)| *painted == at))?;
        Some(Point { x: b.origin.x + b.size.width / 2., y: b.origin.y + b.size.height / 2. })
    })
}

/// Files let go over the window attach once each, on the composer's field as on the conversation.
/// AppKit gives the field its drops itself, which GPUI headless does not show.
#[cfg(not(target_os = "macos"))]
fn a_drop_attaches_each_file_once() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dropped");
    std::fs::create_dir_all(&dir).unwrap();
    let files: Vec<PathBuf> = ["one.txt", "two.txt", "three.txt"].map(|name| dir.join(name)).into();
    files.iter().for_each(|file| std::fs::write(file, "text").unwrap());
    for (target, count, held) in ["composer.field", "thread"]
        .into_iter()
        .flat_map(|target| [(target, 1, false), (target, 3, false), (target, 1, true), (target, 3, true)])
    {
        let text = nd_gpui::gpui_platform::current_platform(true).text_system();
        let mut cx =
            HeadlessAppContext::with_platform(text, Arc::new(()), nd_gpui::gpui_platform::current_headless_renderer);
        let cx = &mut cx;
        let mut window = None;
        // What nd's runtime passes on as `SystemEvent::FileDrop`.
        let dropped = Rc::new(RefCell::new(Vec::new()));
        let host = &cx.update(|cx| {
            GpuiHost::builder().quit_when_empty(false).start(cx, |app| {
                let backend = app.backend_as::<GpuiBackend>().unwrap().clone();
                let drops = dropped.clone();
                backend.on_file_drop(move |window, paths, at| drops.borrow_mut().push((window, paths, at)));
                app.set_global(nd::components::Chrome(GpuiChrome::new(backend)));
                window = Some(messages::open_demo_with(app, (960., 620.), Some(ALEX)).id());
            })
        });
        let window = window.unwrap();
        settle(cx, host);
        let at = centre(host, window, target).expect(target);
        let (position, modifiers) = (point(px(at.x), px(at.y)), Modifiers::default());
        let paths = ExternalPaths(files[..count].to_vec().into());
        // Wayland names the files at once, or only after they were let go.
        let events = if held {
            vec![
                FileDropEvent::Awaited(Some((position, modifiers))),
                FileDropEvent::Held { position, modifiers },
                FileDropEvent::Arrived(Some(paths)),
            ]
        } else {
            vec![
                FileDropEvent::Entered { position, paths },
                FileDropEvent::Pending { position },
                FileDropEvent::Submit { position },
            ]
        };
        for event in events {
            cx.update(|gcx| {
                host.window_handle(window)
                    .unwrap()
                    .update(gcx, |_, window, cx| window.dispatch_event(PlatformInput::FileDrop(event), cx))
                    .unwrap();
            });
            draw(cx, host);
        }
        settle(cx, host);
        for (window, paths, position) in dropped.take() {
            let event = nd::system::SystemEvent::FileDrop { window, paths, position: Some(position) };
            cx.update(|gcx| host.update(gcx, |app| messages::notify::event(&event, app)));
        }
        settle(cx, host);
        let mut names = host.read(|app| {
            let tree = app.semantic_window(window).unwrap();
            let chips =
                tree.root.iter().filter(|n| n.test_id.as_deref().is_some_and(|id| id.starts_with("composer.chip.")));
            chips
                .flat_map(|chip| chip.iter().map(|n| n.name.clone()))
                .filter(|n| n.ends_with(".txt"))
                .collect::<Vec<_>>()
        });
        names.sort();
        let mut wanted: Vec<_> = files[..count].iter().map(|f| f.file_name().unwrap().to_str().unwrap()).collect();
        wanted.sort();
        assert_eq!(names, wanted, "{count} on {target}, named late: {held}");
    }
}

/// Ctrl+V of a picture attaches it once, in a conversation and in a new message. Copied text is
/// pasted. AppKit's field takes its pastes itself.
#[cfg(not(target_os = "macos"))]
fn a_pasted_picture_attaches_once() {
    use nd_gpui::gpui::{ClipboardEntry, ClipboardItem, Image, ImageFormat};

    let text = nd_gpui::gpui_platform::current_platform(true).text_system();
    let mut cx =
        HeadlessAppContext::with_platform(text, Arc::new(()), nd_gpui::gpui_platform::current_headless_renderer);
    let cx = &mut cx;
    let mut window = None;
    let host = &cx.update(|cx| {
        GpuiHost::builder().quit_when_empty(false).start(cx, |app| {
            let backend = app.backend_as::<GpuiBackend>().unwrap().clone();
            app.set_global(nd::components::Chrome(GpuiChrome::new(backend)));
            window = Some(messages::open_demo_with(app, (960., 620.), Some(ALEX)).id());
        })
    });
    let window = window.unwrap();
    settle(cx, host);
    for composer in ["composer", "new-chat-composer"] {
        if composer == "new-chat-composer" {
            let at = centre(host, window, "new-chat").unwrap();
            click(cx, host, window, at);
        }
        let (field, chip) = (format!("{composer}.field"), format!("{composer}.chip."));
        let at = centre(host, window, &field).unwrap();
        click(cx, host, window, at);
        let now = || {
            host.read(|app| {
                let tree = app.semantic_window(window).unwrap();
                let id = |n: &nd_ui::SemanticNode, id: &str| n.test_id.as_deref().is_some_and(|at| at.starts_with(id));
                let text = tree.root.iter().find(|n| id(n, &field)).unwrap().value.clone().unwrap_or_default();
                (text, tree.root.iter().filter(|n| id(n, &chip)).count())
            })
        };
        cx.update(|gcx| gcx.write_to_clipboard(ClipboardItem::new_string("words".into())));
        press(cx, host, window, "ctrl-v");
        let picture = Image::from_bytes(ImageFormat::Png, b"pixels".to_vec());
        cx.update(|gcx| gcx.write_to_clipboard(ClipboardItem { entries: vec![ClipboardEntry::Image(picture)] }));
        press(cx, host, window, "ctrl-v");
        // Long enough for a second one to show.
        let end = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        while std::time::Instant::now() < end || now() != ("words".to_owned(), 1) {
            let late = end + std::time::Duration::from_secs(15);
            assert!(std::time::Instant::now() < late, "{composer}: {:?}", now());
            draw(cx, host);
        }
    }
}

/// What was meant for New Message and reaches the conversation that took its place.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Late {
    /// The second half of a double click.
    Click,
    /// The same, and Return, that waited in line behind a frame that took long.
    QueuedClick,
    QueuedReturn,
    /// Return that is still down, by its repeats.
    Held,
}

/// With as many files as it takes, a new message keeps its field and Send in the window, and so
/// does the conversation that gets them. There nothing but their own button sends them, which
/// stands where New Message had nothing to click.
fn a_new_message_stays_in_reach() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("many");
    std::fs::create_dir_all(&dir).unwrap();
    let files: Vec<PathBuf> = (0..102).map(|n| dir.join(format!("a-file-with-a-long-name-{n:03}.txt"))).collect();
    files.iter().for_each(|file| std::fs::write(file, "text").unwrap());
    let sizes = [(960., 620.), (400., 700.)];
    let sizes = sizes.into_iter().take(if Preset::current() == Preset::Adwaita { 2 } else { 1 });
    let late = [(Late::Click, 100, 3), (Late::QueuedClick, 1, 3), (Late::QueuedReturn, 2, 1), (Late::Held, 2, 1)];
    for ((width, height), (late, files_now, lines)) in sizes.flat_map(|size| late.map(|late| (size, late))) {
        // The emoji button is where Send was, and GPUI headless has no Character Viewer.
        if late == Late::QueuedClick && cfg!(target_os = "macos") {
            continue;
        }
        let text = nd_gpui::gpui_platform::current_platform(true).text_system();
        let mut cx =
            HeadlessAppContext::with_platform(text, Arc::new(()), nd_gpui::gpui_platform::current_headless_renderer);
        let cx = &mut cx;
        let mut window = None;
        let host = &cx.update(|cx| {
            GpuiHost::builder().quit_when_empty(false).start(cx, |app| {
                let backend = app.backend_as::<GpuiBackend>().unwrap().clone();
                app.set_global(nd::components::Chrome(GpuiChrome::new(backend)));
                window = Some(messages::open_demo_with(app, (width, height), None).id());
            })
        });
        let window = window.unwrap();
        settle(cx, host);
        let count = |prefix: &str| {
            host.read(|app| {
                let tree = app.semantic_window(window).unwrap();
                let ours = |n: &&nd_ui::SemanticNode| n.test_id.as_deref().is_some_and(|id| id.starts_with(prefix));
                tree.root.iter().filter(ours).count()
            })
        };
        let wait = |cx: &mut HeadlessAppContext, what: &str, done: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !done() {
                assert!(std::time::Instant::now() < end, "{width}: {what}");
                draw(cx, host);
            }
        };
        let inside = |id: &str| {
            let at = bounds(host, window, id).expect(id);
            assert!(at.origin.y >= 0. && at.origin.y + at.size.height <= height, "{width}: {id} at {at:?}");
        };
        let save = |cx: &mut HeadlessAppContext, name: &str| {
            let native = host.window_handle(window).unwrap();
            let image = cx.capture_screenshot(native).unwrap();
            let name = format!("{name}-{width}-{:?}.png", Preset::current());
            image.save(PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("frame").join(name)).unwrap();
        };
        if width > 900. {
            for id in ["new-chat", "new-chat-cancel"] {
                let at = centre(host, window, id).expect(id);
                click(cx, host, window, at);
            }
            assert_eq!(count("new-chat-to"), 0);
        }
        for id in ["new-chat", "new-chat-to"] {
            let at = centre(host, window, id).expect(id);
            click(cx, host, window, at);
        }
        press(cx, host, window, "1 5 5 5 5 5 5 0 1 2 3 enter");
        assert!(bounds(host, window, "recipient-0").is_some());
        let opened = if files_now == 100 { files.clone() } else { files[..files_now].to_vec() };
        let opened = nd::system::SystemEvent::OpenFiles(opened);
        cx.update(|gcx| host.update(gcx, |app| messages::notify::event(&opened, app)));
        settle(cx, host);
        assert_eq!(count("new-chat-composer.chip."), files_now);
        inside("new-chat-composer.files");
        inside("new-chat-composer.field");
        // Nothing to press for files alone.
        assert_eq!(count("new-chat-composer.send"), 0);
        let field = centre(host, window, "new-chat-composer.field").unwrap();
        click(cx, host, window, field);
        let line = bounds(host, window, "new-chat-composer.field").unwrap().size.height;
        press(cx, host, window, if lines == 3 { "h i shift-enter h i shift-enter h i" } else { "h i" });
        settle(cx, host);
        let grown = bounds(host, window, "new-chat-composer.field").unwrap().size.height;
        assert_eq!(lines == 3, grown > line + 20., "{width}: {line} to {grown}");
        inside("new-chat-composer.field");
        inside("new-chat-composer.send");
        let later = bounds(host, window, "new-chat-files-later").expect("what becomes of the files");
        assert!(later.origin.x + later.size.width <= width, "{width}: {later:?}");
        if files_now == 100 {
            save(cx, "new-files");
        }

        let clickable = host.read(|app| {
            let tree = app.semantic_window(window).unwrap();
            let shown = bounds(host, window, "new-chat-composer.files").unwrap();
            let there = |node: &&nd_ui::SemanticNode| {
                let id = node.test_id.as_deref().unwrap_or_default();
                let control = node.kind == "Button" || id == "new-chat-to" || id.ends_with(".field");
                let scrolled = id.contains(".remove.")
                    && node.bounds.is_none_or(|at| {
                        at.origin.y + at.size.height <= shown.origin.y
                            || at.origin.y >= shown.origin.y + shown.size.height
                    });
                control && !scrolled
            };
            let nodes = tree.root.iter().filter(there);
            let drawn = |id: &str, mut at: Rect| {
                if id.contains(".remove.") {
                    let end = (at.origin.y + at.size.height).min(shown.origin.y + shown.size.height);
                    at.origin.y = at.origin.y.max(shown.origin.y);
                    at.size.height = end - at.origin.y;
                }
                at
            };
            let nodes = nodes.filter_map(|node| Some((node.test_id.clone()?, node.bounds?)));
            nodes.map(|(id, at)| (id.clone(), drawn(&id, at))).collect::<Vec<_>>()
        });
        for id in ["new-chat-to", "new-chat-composer.field", "new-chat-composer.send"] {
            assert!(clickable.iter().any(|(at, _)| at == id), "{id} in {clickable:?}");
        }
        assert!(clickable.iter().any(|(id, _)| id.starts_with("new-chat-composer.remove.")));
        let store = host.read(|app| messages::bridge::store(app).unwrap());
        let uploads = || {
            let state = store.state();
            let files = state.messages.values().flatten().flat_map(|message| &message.attachments);
            files.filter(|file| file.guid.starts_with("demo-upload-")).count()
        };
        let before = uploads();
        let send = centre(host, window, "new-chat-composer.send").unwrap();
        let pointer = |cx: &mut HeadlessAppContext| {
            cx.update(|gcx| {
                host.update(gcx, |app| {
                    for phase in [PointerPhase::Down, PointerPhase::Up] {
                        let input =
                            SyntheticInput::Pointer { phase, at: send, button: MouseButton::Left, click_count: 1 };
                        app.synthesize(window, &input).expect("posted");
                    }
                })
            });
        };
        let there = || count("composer.handed.chip.") == files_now && count("new-chat-composer.field") == 0;
        if late == Late::Click {
            post_double_click(cx, host, window, send);
        } else {
            pointer(cx);
        }
        if matches!(late, Late::QueuedClick | Late::QueuedReturn) {
            // The app has the conversation up, and GPUI has not drawn it.
            let end = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !there() {
                assert!(std::time::Instant::now() < end, "{width} {late:?}: the conversation");
                cx.update(|gcx| host.update(gcx, nd::system::run_pending));
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            if late == Late::QueuedClick {
                pointer(cx)
            } else {
                hold_return(cx, host, window)
            }
            for stall in [50, 850] {
                std::thread::sleep(std::time::Duration::from_millis(stall));
                cx.update(|gcx| host.update(gcx, nd::system::run_pending));
            }
        }
        wait(cx, "the conversation", &there);
        if late == Late::Held {
            for _ in 0..3 {
                let repeat = PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: nd_ui::Keystroke::parse("enter").unwrap(),
                    is_held: true,
                    prefer_character_input: false,
                });
                cx.update(|gcx| {
                    let native = host.window_handle(window).unwrap();
                    native.update(gcx, |_, window, cx| window.dispatch_event(repeat, cx)).unwrap();
                });
                settle(cx, host);
            }
        }
        settle(cx, host);
        let waiting = |cx: &mut HeadlessAppContext| {
            settle(cx, host);
            assert_eq!((count("composer.handed.chip."), uploads()), (files_now, before), "{width} {late:?}");
            assert_eq!(store.pending_sends(), 0, "{width} {late:?}");
        };
        waiting(cx);
        inside("composer.field");
        inside("composer.handed");
        if files_now == 100 {
            save(cx, "handed-files");
        }
        // The whole row takes the place of the files, whose own controls are at the same chips.
        for id in ["composer.handed.send", "composer.handed.discard", "composer.handed"] {
            inside(id);
            let ours = bounds(host, window, id).unwrap();
            let apart = |at: &Rect| {
                at.origin.x + at.size.width <= ours.origin.x
                    || ours.origin.x + ours.size.width <= at.origin.x
                    || at.origin.y + at.size.height <= ours.origin.y
                    || ours.origin.y + ours.size.height <= at.origin.y
            };
            let files = |at: &str| id == "composer.handed" && at.starts_with("new-chat-composer.remove.");
            let under: Vec<_> = clickable.iter().filter(|(at, place)| !files(at) && !apart(place)).collect();
            assert!(under.is_empty(), "{width} {late:?}: {id} at {ours:?} is over {under:?}");
        }
        // The click landed on the emoji button.
        if late == Late::QueuedClick {
            press(cx, host, window, "escape");
            let field = centre(host, window, "composer.field").unwrap();
            click(cx, host, window, field);
        }
        // The field has the focus, and Return sends what is typed in it.
        press(cx, host, window, "enter y o enter");
        let texts = || store.state().messages.values().flatten().filter(|row| row.from_me && row.text == "yo").count();
        wait(cx, "the text", &|| texts() == 1 && store.pending_sends() == 0);
        waiting(cx);
        if late == Late::Click {
            // An error stands over nothing of the row, and the row stays where it is.
            let row = bounds(host, window, "composer.handed");
            let mut events = store.events();
            store.report("Not attached: the disk is full".into());
            while let Ok(event) = events.try_recv() {
                cx.update(|gcx| host.update(gcx, |app| messages::bridge::Bridge::deliver(app, Ok(event))));
            }
            settle(cx, host);
            save(cx, "handed-error");
            let problem = bounds(host, window, "problem").expect("the error");
            let field = bounds(host, window, "composer.field").unwrap();
            assert!(problem.origin.y + problem.size.height <= field.origin.y, "{width}: {problem:?} {field:?}");
            assert_eq!(bounds(host, window, "composer.handed"), row, "{width}");
            let at = centre(host, window, "composer.handed.send").unwrap();
            click(cx, host, window, at);
        } else {
            let focused = || {
                host.read(|app| {
                    let tree = app.semantic_window(window).unwrap();
                    let node = tree.root.iter().find(|node| node.test_id.as_deref() == Some("composer.handed.send"));
                    node.is_some_and(|node| node.focused)
                })
            };
            for _ in 0..40 {
                if !focused() {
                    press(cx, host, window, "shift-tab");
                }
            }
            assert!(focused(), "{width} {late:?}: no way there by keyboard");
            press(cx, host, window, "enter");
        }
        assert_eq!(count("composer.handed"), 0);
        wait(cx, "the files", &|| uploads() + store.pending_sends() >= before + files_now);
    }
}

/// Input that was made for what was on screen before, and meets controls that were not.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Early {
    /// A click in the field of a second new message, of text alone, where the conversation has Send Files.
    SendFiles,
    /// Return that went down in the field, repeats on Send Files and is let go there.
    Repeat,
    /// Return for a new message, into a conversation with a draft of its own.
    Draft,
    /// A click in the field, where the conversation has a chip's remove button.
    Remove,
}

fn input_from_before_does_nothing(early: Early) {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("early");
    std::fs::create_dir_all(&dir).unwrap();
    let files: Vec<PathBuf> = (0..10).map(|n| dir.join(format!("a-file-with-a-long-name-{n:03}.txt"))).collect();
    files.iter().for_each(|file| std::fs::write(file, "text").unwrap());
    let text = nd_gpui::gpui_platform::current_platform(true).text_system();
    let mut cx =
        HeadlessAppContext::with_platform(text, Arc::new(()), nd_gpui::gpui_platform::current_headless_renderer);
    let cx = &mut cx;
    let mut window = None;
    let host = &cx.update(|cx| {
        GpuiHost::builder().quit_when_empty(false).start(cx, |app| {
            let backend = app.backend_as::<GpuiBackend>().unwrap().clone();
            app.set_global(nd::components::Chrome(GpuiChrome::new(backend)));
            window = Some(messages::open_demo_with(app, (960., 620.), None).id());
        })
    });
    let window = window.unwrap();
    settle(cx, host);
    let store = host.read(|app| messages::bridge::store(app).unwrap());
    let placed = |prefix: &str| {
        host.read(|app| {
            let tree = app.semantic_window(window).unwrap();
            let ours = tree.root.iter().filter(|node| node.test_id.as_deref().is_some_and(|id| id.starts_with(prefix)));
            ours.map(|node| node.bounds).collect::<Vec<_>>()
        })
    };
    let count = |prefix: &str| placed(prefix).len();
    let open_files = |cx: &mut HeadlessAppContext, files: &[PathBuf]| {
        let opened = nd::system::SystemEvent::OpenFiles(files.to_vec());
        cx.update(|gcx| host.update(gcx, |app| messages::notify::event(&opened, app)));
        settle(cx, host);
    };
    let write = |cx: &mut HeadlessAppContext, files: &[PathBuf]| {
        for id in ["new-chat", "new-chat-to"] {
            let at = centre(host, window, id).expect(id);
            click(cx, host, window, at);
        }
        press(cx, host, window, "1 5 5 5 5 5 5 0 1 2 3 enter");
        if !files.is_empty() {
            open_files(cx, files);
        }
        let field = centre(host, window, "new-chat-composer.field").unwrap();
        click(cx, host, window, field);
        press(cx, host, window, "h i");
    };
    let tap = |cx: &mut HeadlessAppContext, at: Point| {
        cx.update(|gcx| {
            host.update(gcx, |app| {
                for phase in [PointerPhase::Down, PointerPhase::Up] {
                    let input = SyntheticInput::Pointer { phase, at, button: MouseButton::Left, click_count: 1 };
                    app.synthesize(window, &input).expect("posted");
                }
            })
        });
    };
    let send = |cx: &mut HeadlessAppContext| tap(cx, centre(host, window, "new-chat-composer.send").unwrap());
    let there = || count("new-chat-composer.field") == 0 && count("composer.field") == 1;
    let start = std::time::Instant::now();
    let in_time = || assert!(start.elapsed() < std::time::Duration::from_secs(60), "{early:?}: the conversation");

    let first = if early == Early::Remove { 8 } else { 2 };
    write(cx, &files[..first]);
    send(cx);
    while !there() {
        in_time();
        draw(cx, host);
    }
    settle(cx, host);
    assert_eq!(count("composer.handed.chip."), first);
    let send_files = centre(host, window, "composer.handed.send").unwrap();
    let removes = placed("composer.handed.remove.");
    let uploads = || {
        let state = store.state();
        let files = state.messages.values().flatten().flat_map(|message| &message.attachments);
        files.filter(|file| file.guid.starts_with("demo-upload-")).count() + store.pending_sends()
    };
    let before = uploads();

    if early == Early::Repeat {
        let key = || nd_ui::Keystroke::parse("enter").unwrap();
        let dispatch = |cx: &mut HeadlessAppContext, input: PlatformInput| {
            cx.update(|gcx| {
                let native = host.window_handle(window).unwrap();
                native.update(gcx, |_, window, cx| window.dispatch_event(input, cx)).unwrap();
            });
            settle(cx, host);
        };
        let down =
            |is_held| PlatformInput::KeyDown(KeyDownEvent { keystroke: key(), is_held, prefer_character_input: false });
        let focused = || {
            host.read(|app| {
                let tree = app.semantic_window(window).unwrap();
                tree.root.iter().any(|node| node.test_id.as_deref() == Some("composer.handed.send") && node.focused)
            })
        };
        dispatch(cx, down(false));
        for _ in 0..40 {
            if !focused() {
                press(cx, host, window, "shift-tab");
            }
        }
        assert!(focused());
        dispatch(cx, down(true));
        dispatch(cx, PlatformInput::KeyUp(KeyUpEvent { keystroke: key() }));
        assert_eq!((count("composer.handed.chip."), uploads()), (first, before), "{early:?}");
        return;
    }
    if early == Early::Draft {
        open_files(cx, &files[9..]);
        assert_eq!(count("composer.chip."), 1);
        press(cx, host, window, "d r a f t");
    }
    let more = if early == Early::SendFiles { 0 } else { 1 };
    write(cx, &files[first..first + more]);
    let field = bounds(host, window, "new-chat-composer.field").unwrap();
    let in_field = |at: &Point| {
        (field.origin.x..field.origin.x + field.size.width).contains(&at.x)
            && (field.origin.y..field.origin.y + field.size.height).contains(&at.y)
    };
    let middle = |at: Rect| Point { x: at.origin.x + at.size.width / 2., y: at.origin.y + at.size.height / 2. };
    let target = match early {
        Early::Remove => removes.into_iter().flatten().map(middle).find(in_field),
        _ => Some(send_files).filter(in_field),
    };
    assert!(early == Early::Draft || target.is_some(), "{early:?}: nothing to hit in {field:?}");
    send(cx);
    // The app has the conversation up, and GPUI has not drawn it.
    while !there() {
        in_time();
        cx.update(|gcx| host.update(gcx, nd::system::run_pending));
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    match target.filter(|_| early != Early::Draft) {
        Some(at) => tap(cx, at),
        None => cx.update(|gcx| {
            host.update(gcx, |app| {
                app.synthesize(window, &SyntheticInput::Key(nd_ui::Keystroke::parse("enter").unwrap())).unwrap()
            })
        }),
    }
    for stall in [50, 850] {
        std::thread::sleep(std::time::Duration::from_millis(stall));
        cx.update(|gcx| host.update(gcx, nd::system::run_pending));
    }
    settle(cx, host);
    let kept = (count("composer.handed.chip."), count("composer.chip."), uploads());
    assert_eq!(kept, (first + more, usize::from(early == Early::Draft), before), "{early:?}");
}

/// Ignored until nd has the rule that input acts only on what was on screen when it was made (`press-age`).
/// `FRAME_IGNORED=1` runs them alone, each in a process of its own.
const IGNORED: [Early; 4] = [Early::SendFiles, Early::Repeat, Early::Draft, Early::Remove];

/// After a conversation was scrolled, a click on a picture or a document in it opens that one's
/// preview: the rows that left the view, above and below, take none of it.
fn a_click_after_scrolling_opens_what_it_is_on() {
    let text = nd_gpui::gpui_platform::current_platform(true).text_system();
    let mut cx =
        HeadlessAppContext::with_platform(text, Arc::new(()), nd_gpui::gpui_platform::current_headless_renderer);
    let cx = &mut cx;
    let mut window = None;
    let host = &cx.update(|cx| {
        GpuiHost::builder().quit_when_empty(false).start(cx, |app| {
            let backend = app.backend_as::<GpuiBackend>().unwrap().clone();
            app.set_global(nd::components::Chrome(GpuiChrome::new(backend)));
            window = Some(messages::open_demo_with(app, (960., 520.), Some(NADIA)).id());
        })
    });
    let window = window.unwrap();
    settle(cx, host);
    let thread = bounds(host, window, "thread").expect("the thread is laid out");
    let middle = Point { x: thread.origin.x + thread.size.width / 2., y: thread.origin.y + thread.size.height / 2. };
    let (top, bottom) = (thread.origin.y + 80., thread.origin.y + thread.size.height - 110.);
    let mut lost = Vec::new();
    let mut hit = std::collections::BTreeMap::new();
    // Up past them all and down again, by flicks long enough to leave a row's last place mid-window.
    for dy in [130., 210., -170., 170., -230.] {
        for _ in 0..(2400. / f32::abs(dy)) as usize {
            two_fingers(cx, host, window, middle, (0., 0.), TouchPhase::Started);
            two_fingers(cx, host, window, middle, (0., dy), TouchPhase::Moved);
            two_fingers(cx, host, window, middle, (0., 0.), TouchPhase::Ended);
            for (id, name) in [
                ("att-demo-att-4", "IMG_1042.HEIC"),
                ("att-demo-att-3", "IMG_0911.HEIC"),
                ("att-demo-file-1", "Booking confirmation.pdf"),
            ] {
                let Some(at) = drawn(host, window, id).filter(|at| (top..bottom).contains(&at.y)) else { continue };
                *hit.entry(id).or_insert(0) += 1;
                // On a Mac a picture opens on a double click.
                if cfg!(target_os = "macos") && name.ends_with(".HEIC") {
                    double_click(cx, host, window, at);
                } else {
                    click(cx, host, window, at);
                }
                for _ in 0..20 {
                    if preview(host, window).is_some() {
                        break;
                    }
                    draw(cx, host);
                }
                let Some(shown) = preview(host, window) else {
                    lost.push(format!("{id} at {} after {dy}: nothing", at.y));
                    continue;
                };
                settle(cx, host);
                let title = host.read(|app| app.window(shown).unwrap().title().clone());
                if title.as_ref() != name {
                    lost.push(format!("{id} at {} after {dy}: another one", at.y));
                }
                press(cx, host, shown, "escape");
                assert_eq!(preview(host, window), None, "Escape closes the preview of {id}");
            }
        }
    }
    assert!(hit.len() == 3 && hit.values().all(|n| *n > 1), "clicked {hit:?}");
    assert!(lost.is_empty(), "of {hit:?}: {lost:#?}");
}

/// The pump that carries store events to the views does not run headless.
fn refresh(cx: &mut HeadlessAppContext, host: &GpuiHost) {
    let event = messages_core::StoreEvent::Thread(ALEX.into());
    cx.update(|gcx| host.update(gcx, |app| messages::bridge::Bridge::deliver(app, Ok(event))));
    settle(cx, host);
}

/// Reacting through the menu, from the quick row and from the picker, taking the reaction back, and replying from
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
    let (guid, bubble) = from_alex(cx, host, window);
    let expect = |cx: &mut HeadlessAppContext, glyph: Option<&str>| {
        let mine = || {
            let state = store.state();
            let tapbacks = &state.find_message(ALEX, &guid).unwrap().tapbacks;
            let mine = tapbacks.iter().find(|t| t.from_me);
            mine.map(|t| messages_core::tapback_glyph(t.kind, t.emoji.as_deref()).to_owned())
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while mine().as_deref() != glyph {
            assert!(std::time::Instant::now() < deadline, "{:?}, not {glyph:?}", mine());
            draw(cx, host);
        }
        // The request that put it there is counted once the server has answered.
        std::thread::sleep(std::time::Duration::from_millis(200));
        refresh(cx, host);
        assert!(menu(host, window).is_empty(), "picking closes the menu");
    };
    let quick = || {
        let rows = menu(host, window);
        let end = rows.iter().position(|(name, _)| name == "More Reactions").unwrap();
        rows[..end].to_vec()
    };
    let names = |rows: &[(String, Option<bool>)]| rows.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>();

    right_click(cx, host, window, bubble);
    assert_eq!(names(&quick()), ["Love", "Like", "Dislike", "Laugh", "Emphasize", "Question"]);
    assert_eq!(names(&menu(host, window))[7..], ["Reply", "Copy"]);
    let laugh = menu_item(host, window, "Laugh");
    click(cx, host, window, laugh);
    expect(cx, Some("\u{1F602}"));
    right_click(cx, host, window, bubble);
    assert_eq!(quick()[0], ("Laugh".to_owned(), Some(true)), "what is used most comes first, and is on");
    assert!(quick()[1..].iter().all(|(_, on)| *on == Some(false)));
    let laugh = menu_item(host, window, "Laugh");
    click(cx, host, window, laugh);
    expect(cx, None);

    // The button for the rest, a search, and Return takes the first match.
    let more = |cx: &mut HeadlessAppContext| {
        right_click(cx, host, window, bubble);
        let at = menu_item(host, window, "More Reactions");
        click(cx, host, window, at);
    };
    right_click(cx, host, window, bubble);
    press(cx, host, window, "right left enter");
    assert!(host.backend().picker_open(window), "more opens the picker");
    press(cx, host, window, "f i r e enter");
    expect(cx, Some("\u{1F525}"));
    assert!(!host.backend().picker_open(window));
    right_click(cx, host, window, bubble);
    assert!(quick().contains(&("fire".to_owned(), Some(true))), "the reaction of mine is in the quick row");
    press(cx, host, window, "escape");
    // The picker opens on it, and picking it again takes it off.
    more(cx);
    press(cx, host, window, "enter");
    expect(cx, None);
    more(cx);
    press(cx, host, window, "f i r e enter");
    expect(cx, Some("\u{1F525}"));
    more(cx);
    press(cx, host, window, "escape");
    assert!(!host.backend().picker_open(window));
    expect(cx, Some("\u{1F525}"));

    // An open menu does what it shows, whatever has changed under it.
    right_click(cx, host, window, bubble);
    let like = quick().iter().position(|(name, _)| name == "Like").unwrap();
    assert_eq!(quick()[like].1, Some(false));
    let at = menu_item(host, window, "Like");
    react(cx, host, &guid, "\u{1F44D}");
    click(cx, host, window, at);
    expect(cx, Some("\u{1F44D}"));

    // A menu and a picker close once their message is unsent.
    let sent = (**store.state().find_message(ALEX, &guid).unwrap()).clone();
    let unsent = messages_core::Message { date_retracted: Some(messages::ui::now_ms()), ..sent.clone() };
    let becomes = |cx: &mut HeadlessAppContext, message| {
        store.apply_message(message, messages_core::store::Arrival::CatchUp);
        refresh(cx, host);
        time.set(time.get() + 1.);
        settle(cx, host);
    };
    right_click(cx, host, window, bubble);
    assert!(!menu(host, window).is_empty());
    becomes(cx, unsent.clone());
    assert!(menu(host, window).is_empty(), "it was for the message as it was");
    becomes(cx, sent.clone());
    more(cx);
    assert!(host.backend().picker_open(window));
    becomes(cx, unsent);
    assert!(!host.backend().picker_open(window));
    expect(cx, Some("\u{1F44D}"));
    becomes(cx, sent);

    // A double click brings the reactions alone, a picture's menu its own commands under them.
    // A preset can set its menu a pixel off, for the border.
    let opened_at = |x: f32, y: f32| {
        let at = open_menu(host, window).and_then(|menu| menu.bounds).expect("a menu").origin;
        assert!((at.x - x).abs() < 2. && (at.y - y).abs() < 2., "{at:?}, not at {x}, {y}");
    };
    double_click(cx, host, window, bubble);
    assert_eq!(menu(host, window).len(), 7);
    opened_at(bubble.x, bubble.y + 12.);
    let at = menu_item(host, window, "More Reactions");
    click(cx, host, window, at);
    assert!(host.backend().picker_open(window), "more opens the picker from there too");
    press(cx, host, window, "escape");
    // Near its top, where the menu has room under the pointer.
    let video = bounds(host, window, "att-demo-video-1").unwrap().origin;
    let video = Point { x: video.x + 40., y: video.y + 20. };
    right_click(cx, host, window, video);
    opened_at(video.x, video.y);
    assert_eq!(quick().len(), 6);
    assert_eq!(names(&menu(host, window))[7..], ["Reply", "Open", "Save As\u{2026}", "Copy", "Copy File Name"]);
    press(cx, host, window, "escape");

    // Wherever the message is, a third click that slips is beside the menu.
    let texts: Vec<Point> = {
        let guids: Vec<String> = store.state().messages[ALEX].iter().map(|m| m.guid.clone()).collect();
        guids.iter().filter_map(|guid| centre(host, window, &format!("bubble-{guid}-0"))).collect()
    };
    let height = messages::DEFAULT_SIZE.1;
    for at in texts.into_iter().filter(|at| at.y > 80. && at.y < height - 60.) {
        std::thread::sleep(std::time::Duration::from_millis(500));
        double_click(cx, host, window, at);
        let Some(menu) = open_menu(host, window).and_then(|menu| menu.bounds) else { continue };
        let clear = at.y + 8. < menu.origin.y || at.y - 8. > menu.origin.y + menu.size.height;
        assert!(clear, "{at:?} is on {menu:?}");
        let before = store.state().messages[ALEX].clone();
        click(cx, host, window, Point { x: at.x + 6., y: at.y + 6. });
        assert!(store.state().messages[ALEX] == before, "a third click at {at:?} chose something");
        press(cx, host, window, "escape");
    }

    let replying = || store.state().replying_to.get(ALEX).cloned();
    let stop_replying = |cx: &mut HeadlessAppContext| {
        let mut events = store.events();
        store.set_replying_to(ALEX, None);
        while let Ok(event) = events.try_recv() {
            cx.update(|gcx| host.update(gcx, |app| messages::bridge::Bridge::deliver(app, Ok(event))));
        }
        time.set(time.get() + 1.);
        settle(cx, host);
        assert_eq!(from_alex(cx, host, window).1, bubble, "the conversation is back where it was");
    };
    // Past the reactions and who gave them.
    right_click(cx, host, window, bubble);
    press(cx, host, window, "down down down enter");
    assert_eq!(replying().as_deref(), Some(guid.as_str()));
    stop_replying(cx);

    // Longer than nd takes a lift for a fling after the last move.
    let hold = || std::thread::sleep(std::time::Duration::from_millis(60));
    let lift = |cx: &mut HeadlessAppContext, dx: f32, end: TouchPhase| {
        drag_two_fingers(cx, host, window, bubble, dx);
        hold();
        two_fingers(cx, host, window, bubble, (0., 0.), end);
        time.set(time.get() + 2.);
        // The spring back goes by the wall clock.
        std::thread::sleep(std::time::Duration::from_millis(700));
        settle(cx, host);
        replying()
    };
    assert_eq!(lift(cx, 40., TouchPhase::Ended), None, "too short a swipe does not reply");
    assert_eq!(lift(cx, -120., TouchPhase::Ended), None, "nothing is to the left");
    assert_eq!(lift(cx, 240., TouchPhase::Cancelled), None, "an interrupted swipe does not reply, however long");
    assert_eq!(lift(cx, 80., TouchPhase::Ended).as_deref(), Some(guid.as_str()));
    stop_replying(cx);
    two_fingers(cx, host, window, bubble, (0., 0.), TouchPhase::Started);
    for _ in 0..4 {
        two_fingers(cx, host, window, bubble, (20., -40.), TouchPhase::Moved);
    }
    // Without a fling: nd's GPUI list (`sync_list`, `ListState::scroll_to_end`) keeps one that still
    // glides when its rows are replaced, so the next conversation would not open at its newest message.
    hold();
    two_fingers(cx, host, window, bubble, (0., 0.), TouchPhase::Ended);
    assert_eq!(replying(), None, "a scroll that drifts sideways stays a scroll");

    // What was opened over a message does nothing once another conversation is on screen.
    let show = |cx: &mut HeadlessAppContext, chat: &str| {
        messages::rt::handle().block_on(store.select_chat(Some(chat)));
        cx.update(|gcx| {
            host.update(gcx, |app| messages::bridge::Bridge::deliver(app, Ok(messages_core::StoreEvent::Selection)))
        });
        time.set(time.get() + 1.);
        settle(cx, host);
    };
    let late = |cx: &mut HeadlessAppContext, choose: &dyn Fn(&mut HeadlessAppContext)| {
        let before = store.state().messages[ALEX].clone();
        show(cx, FAMILY);
        assert!(menu(host, window).is_empty() && !host.backend().picker_open(window), "it closes with the chat");
        choose(cx);
        std::thread::sleep(std::time::Duration::from_millis(200));
        refresh(cx, host);
        assert!(store.state().messages[ALEX] == before, "it still acted on the conversation left behind");
        assert_eq!(replying(), None);
        show(cx, ALEX);
    };
    let (_, bubble) = from_alex(cx, host, window);
    right_click(cx, host, window, bubble);
    let at = menu_item(host, window, "Love");
    late(cx, &|cx| click(cx, host, window, at));
    let (_, bubble) = from_alex(cx, host, window);
    right_click(cx, host, window, bubble);
    let at = menu_item(host, window, "Reply");
    late(cx, &|cx| click(cx, host, window, at));
    let (_, bubble) = from_alex(cx, host, window);
    right_click(cx, host, window, bubble);
    let at = menu_item(host, window, "More Reactions");
    click(cx, host, window, at);
    assert!(host.backend().picker_open(window));
    late(cx, &|cx| press(cx, host, window, "f i r e enter"));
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

    // Through the demo's server, or its next chat list would put the conversation back.
    store.send(FAMILY, "On the way", None);
    let sent = || {
        let state = store.state();
        let last = state.messages[FAMILY].last().unwrap();
        last.text == "On the way" && last.guid.starts_with("demo-msg-")
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !sent() {
        assert!(std::time::Instant::now() < deadline, "the message is not sent");
        draw(&mut cx, &host);
    }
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
                .env("XDG_STATE_HOME", dir.join("state"))
                .status()
                .unwrap();
            assert!(status.success(), "the {name} captures failed");
        }
        return;
    };
    if let Ok(name) = std::env::var("FRAME_EARLY") {
        return input_from_before_does_nothing(IGNORED.into_iter().find(|early| format!("{early:?}") == name).unwrap());
    }
    if std::env::var_os("FRAME_IGNORED").is_some() {
        let failed = IGNORED.into_iter().filter(|early| {
            let mut run = std::process::Command::new(std::env::current_exe().unwrap());
            !run.env("FRAME_EARLY", format!("{early:?}")).status().unwrap().success()
        });
        let failed: Vec<_> = failed.collect();
        assert!(failed.is_empty(), "{failed:?}");
        return;
    }
    println!("ignored until nd has `press-age`: {IGNORED:?}");
    a_click_after_scrolling_opens_what_it_is_on();
    #[cfg(not(target_os = "macos"))]
    a_drop_attaches_each_file_once();
    #[cfg(not(target_os = "macos"))]
    a_pasted_picture_attaches_once();
    a_new_message_stays_in_reach();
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
                    // Going online reads the open thread again, which would bring the photo back.
                    let store = host.read(|app| messages::bridge::store(app).unwrap());
                    let end = std::time::Instant::now() + std::time::Duration::from_secs(15);
                    let mut online = None;
                    while online.is_none_or(|at| store.state().last_sync_at < at) {
                        assert!(std::time::Instant::now() < end, "the demo did not catch up");
                        if online.is_none() && store.state().status == ConnectionStatus::Online {
                            online = Some(messages::ui::now_ms());
                        }
                        // Does nothing while that pass runs.
                        messages::rt::handle().block_on(store.reconcile());
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    let mut photo =
                        (**store.state().messages[FAMILY].iter().find(|m| !m.attachments.is_empty()).unwrap()).clone();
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
                    let (guid, at) = from_alex(&mut cx, &host, window);
                    react(&mut cx, &host, &guid, "\u{1F525}");
                    right_click(&mut cx, &host, window, at);
                    if matches!(scene, Scene::EmojiPicker) {
                        let more = menu_item(&host, window, "More Reactions");
                        click(&mut cx, &host, window, more);
                        assert!(host.backend().picker_open(window), "the button for the rest opens the picker");
                    }
                }
                Scene::Pull => {
                    let (_, at) = from_alex(&mut cx, &host, window);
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
