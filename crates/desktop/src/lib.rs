//! The Messages window on NativeDesktop. `root.rs` lays out sidebar, conversation and details;
//! `bridge.rs` is the only place store events become view notifies; everything that is not
//! pixels lives in `messages-core`.

pub mod actions;
pub mod bridge;
pub mod composer;
pub mod connect;
pub mod details;
pub mod header;
pub mod message;
pub mod migrate;
pub mod new_chat;
pub mod notify;
pub mod previews;
pub mod reactions;
pub mod root;
pub mod rows;
pub mod rt;
pub mod settings;
pub mod sidebar;
pub mod switcher;
pub mod thread;
pub mod trace;
pub mod ui;
pub mod viewer;

/// Core's scripted Petrel, for tests that need a server.
#[cfg(test)]
#[path = "../../core/src/petrel/fake.rs"]
#[allow(dead_code)]
mod fake;

use nd::prelude::*;

pub const DEFAULT_SIZE: (f32, f32) = (1120., 760.);
pub const MIN_SIZE: (f32, f32) = (720., 480.);
/// Windows and Linux fold the list and the conversation into one page when narrow, so the window
/// can go down to a phone's width.
pub const MIN_SIZE_PAGED: (f32, f32) = (360., 480.);

pub fn app() -> Application {
    Application::new(nd::manifest!())
}

/// Everything the window needs before it opens: settings, key bindings, menus, the bridge.
pub fn init(cx: &mut App) {
    messages_core::image::set_picture_decoder(Box::new(|path, cover| Box::pin(ui::decoded(path, cover))));
    settings::install(cx);
    actions::init(cx);
    composer::init(cx);
    bridge::Bridge::install(cx);
    notify::install(cx);
}

pub fn open(cx: &mut App) -> WindowHandle<root::Root> {
    let min = if nd::theme::Preset::current() == nd::theme::Preset::MacOs { MIN_SIZE } else { MIN_SIZE_PAGED };
    let mut options = WindowOptions::main("main")
        .title("Messages")
        .size(size(px(DEFAULT_SIZE.0), px(DEFAULT_SIZE.1)))
        .min_size(size(px(min.0), px(min.1)));
    // `GPUIX_BACKGROUND=1` opens the window without taking focus, for scripts and screenshots.
    if std::env::var("GPUIX_BACKGROUND").is_ok_and(|v| v == "1") {
        options = options.background();
    }
    cx.open_window(options, |window, cx| cx.new(|cx| root::Root::new(window, cx)))
}

/// The window on the demo conversations with Alex's thread open, the store started before the
/// window opens. For the appearance audit and screenshots, which render one settled frame and
/// run none of the app's async work.
pub fn open_demo(cx: &mut App) -> WindowHandle<root::Root> {
    open_demo_with(cx, DEFAULT_SIZE, Some("iMessage;-;+14155550134"))
}

/// The demo window at `width` x `height` with `chat` open, or none.
pub fn open_demo_with(cx: &mut App, (width, height): (f32, f32), chat: Option<&str>) -> WindowHandle<root::Root> {
    init(cx);
    let config = messages_core::config::Config { demo: true, ..Default::default() };
    let store = {
        let runtime = rt::handle();
        let _guard = runtime.enter();
        root::build_store(&config, runtime.clone(), None).expect("the demo needs no pairing link")
    };
    rt::handle().block_on(async {
        store.start().await;
        store.select_chat(chat).await;
    });
    cx.set_global(bridge::ConfigHandle(config.clone()));
    let options = WindowOptions::main("main").title("Messages").size(size(px(width), px(height)));
    cx.open_window(options, move |window, cx| cx.new(|cx| root::Root::with_store(config, store, window, cx)))
}

pub fn run() -> nd::Result<()> {
    // nd starts this executable again to read files in, and such a copy never gets past
    // `Application::new`: anything before it runs there too, and a thread can end the copy.
    let app = app();
    trace::init();
    // The crash helper gets as far as `Application::run`, so what is for the app alone comes after it.
    let ended = app.run(move |cx| {
        migrate::run();
        // A second launch hands over to the first and exits; demo and test runs skip the lock.
        let instance = if settings::demo_requested() { None } else { rt::claim_instance() };
        if matches!(instance, Some(rt::Claim::Forwarded)) {
            cx.quit();
            return;
        }
        init(cx);
        open(cx);
        if let Some(rt::Claim::Primary(primary)) = instance {
            rt::raise_on_launch(primary, cx);
        }
    });
    bridge::stop_store();
    ended
}
