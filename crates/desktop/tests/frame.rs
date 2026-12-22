//! The window's frame (sidebar, its search and pins, the conversation header, the details, the
//! composer, the empty and new message states) under the desktop presets, drawn by
//! GPUI headless on the demo data and written as PNGs to `$CARGO_TARGET_TMPDIR/frame/`. Runs on
//! macOS (Metal) and Linux (wgpu), where GPUI renders headless. nd reads `ND_PRESET` once per
//! process, so each look runs in a child process of its own.

use std::path::PathBuf;
use std::sync::Arc;

use nd_backend_gpui::{GpuiBackend, GpuiChrome, GpuiHost};
use nd_gpui::gpui::{HeadlessAppContext, px, size};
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
}

const ADWAITA_SCENES: [(&str, Scene, (f32, f32)); 6] = [
    ("split-chat", Scene::Chat, (600., 760.)),
    ("family", Scene::Family, (1120., 1000.)),
    ("paged-family", Scene::Family, (360., 700.)),
    ("paged-new", Scene::NewMessage, (360., 480.)),
    ("paged-details", Scene::Details, (400., 700.)),
    ("narrow-details", Scene::Details, (760., 620.)),
];

const SCENES: [(&str, Scene, (f32, f32)); 11] = [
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
    if preset == Preset::Adwaita {
        sidebar_selection();
    }
    for scheme in [Scheme::Light, Scheme::Dark] {
        for (label, scene, size) in
            SCENES.into_iter().chain(ADWAITA_SCENES.into_iter().filter(|_| preset == Preset::Adwaita))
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
