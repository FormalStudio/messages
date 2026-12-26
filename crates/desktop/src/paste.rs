//! One paste into a message field that the app does itself. nd's field pastes the text of whatever
//! was copied, which for files is their paths, and does not say when it is done.
//!
//! The clipboard is read once, and that is what is pasted. Until it is known what that was, the
//! keys typed behind the paste are held, and go to the field behind it.

#[cfg(target_os = "macos")]
pub use appkit::*;
#[cfg(not(target_os = "macos"))]
pub use gpui::*;

use std::path::{Path, PathBuf};

use nd::components::forms::PastedImage;

/// What one read of the clipboard gave.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Offer {
    /// Only Windows gives these.
    pub files: Vec<PathBuf>,
    pub images: Vec<PastedImage>,
    pub text: Option<String>,
}

impl Offer {
    /// Its text, when that is what a file manager puts beside the files it copied: a path or a file
    /// address in each line.
    pub fn names(&self) -> Option<&String> {
        let named = |line: &str| line.starts_with("file://") || Path::new(line).is_absolute();
        self.text.as_ref().filter(|text| {
            !text.trim().is_empty() && text.lines().map(str::trim).filter(|line| !line.is_empty()).all(named)
        })
    }
}

/// AppKit's field takes copied files and pictures itself, so there is nothing to hold.
#[cfg(target_os = "macos")]
mod appkit {
    use super::Offer;
    use nd::prelude::*;

    pub fn watch(_: &mut App) {}

    pub fn hold() -> u64 {
        0
    }

    pub fn typed(_: u64) -> String {
        String::new()
    }

    pub fn read(_: &mut App, done: impl FnOnce(Offer, &mut App) + 'static) {
        nd::system::spawn(async {}, move |(), cx| done(Offer::default(), cx));
    }

    pub fn give(_: &mut App, _: u64, _: Option<String>, _: bool, _: impl FnOnce(String, &mut App) + 'static) {}
}

#[cfg(not(target_os = "macos"))]
mod gpui {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};

    use nd::components::forms::PastedImage;
    use nd::prelude::*;
    use nd_backend_gpui::GpuiBackend;
    use nd_gpui::gpui::{self, AnyWindowHandle, ClipboardEntry, FocusHandle, Keystroke, KeystrokeEvent};

    use super::Offer;

    /// The field that has the keys.
    #[derive(Clone, PartialEq)]
    struct Field {
        window: AnyWindowHandle,
        focus: Option<FocusHandle>,
    }

    struct Held {
        paste: u64,
        field: Field,
        keys: VecDeque<Keystroke>,
        /// One of `keys` is on its way to the field.
        passing: bool,
    }

    thread_local! {
        /// Where the last key went.
        static LAST: RefCell<Option<Field>> = const { RefCell::new(None) };
        static HELD: RefCell<Option<Held>> = const { RefCell::new(None) };
    }

    static PASTES: AtomicU64 = AtomicU64::new(1);

    struct Watched;

    /// Sees every key before the field does, from here on.
    pub fn watch(cx: &mut App) {
        if cx.try_global::<Watched>().is_some() {
            return;
        }
        let Some(app) = cx.backend_as::<GpuiBackend>().and_then(GpuiBackend::async_app) else { return };
        cx.set_global(Watched);
        app.spawn(async move |cx| cx.update(|cx| cx.intercept_keystrokes(key).detach())).detach();
    }

    fn key(event: &KeystrokeEvent, window: &mut gpui::Window, cx: &mut gpui::App) {
        let field = Field { window: window.window_handle(), focus: window.focused(cx) };
        let ks = &event.keystroke;
        let holds = HELD.with_borrow_mut(|held| {
            let held = held.as_mut().filter(|held| !held.passing && held.field == field && can_wait(ks));
            let Some(held) = held else { return false };
            // Ctrl+V held down is one paste, however long the clipboard takes.
            if !(ks.modifiers.control && ks.key == "v") {
                held.keys.push_back(ks.clone());
            }
            true
        });
        if holds {
            cx.stop_propagation();
        } else {
            LAST.set(Some(field));
        }
    }

    /// Whether `ks` does the same when it is dispatched later. GPUI types the name of a key that has
    /// no text and that it does not know, and it reports a modifier alone as such a key.
    fn can_wait(ks: &Keystroke) -> bool {
        let named = || ks.key_char.is_none() && ks.clone().with_simulated_ime().key_char.is_some();
        match ks.key.as_str() {
            "escape" => false,
            "enter" | "tab" | "space" => true,
            _ => !ks.is_modifier_key() && !named(),
        }
    }

    /// Begins a paste into the field that has the keys.
    pub fn hold() -> u64 {
        let paste = PASTES.fetch_add(1, Ordering::Relaxed);
        HELD.with_borrow_mut(|held| {
            if held.is_none() {
                let field = LAST.take();
                *held = field.map(|field| Held { paste, field, keys: VecDeque::new(), passing: false });
            }
        });
        paste
    }

    /// Ends the hold of `paste`. What was typed behind it, as text.
    pub fn typed(paste: u64) -> String {
        let held = HELD.with_borrow_mut(|held| held.take_if(|held| held.paste == paste));
        let mut text = String::new();
        for ks in held.into_iter().flat_map(|held| held.keys) {
            match (ks.key.as_str(), &ks.key_char) {
                ("backspace", _) => drop(text.pop()),
                ("enter", _) => {}
                (_, Some(typed)) if !ks.modifiers.control && !ks.modifiers.alt => text.push_str(typed),
                _ => {}
            }
        }
        text
    }

    /// Reads all of the clipboard, once.
    pub fn read(cx: &mut App, done: impl FnOnce(Offer, &mut App) + 'static) {
        let backend = cx.backend_as::<GpuiBackend>().cloned();
        let Some((backend, app)) = backend.and_then(|backend| Some((backend.clone(), backend.async_app()?))) else {
            return nd::system::spawn(async {}, move |(), cx| done(Offer::default(), cx));
        };
        app.spawn(async move |cx| {
            let read = cx.update(|cx| cx.read_from_clipboard_async());
            let item = read.await.ok().flatten();
            let mut offer = Offer::default();
            for entry in item.into_iter().flat_map(|item| item.entries) {
                match entry {
                    ClipboardEntry::ExternalPaths(paths) => offer.files.extend(paths.paths().iter().cloned()),
                    ClipboardEntry::Image(image) => offer
                        .images
                        .push(PastedImage { mime: image.format.mime_type().into(), bytes: image.bytes.into() }),
                    ClipboardEntry::String(text) => offer.text.get_or_insert_default().push_str(text.text()),
                }
            }
            backend.defer(move |cx| done(offer, cx));
        })
        .detach();
    }

    /// Ends `paste`: puts `text` in its field at the caret, then the keys held behind it, without
    /// Return unless it `sends`. `lost` gets the text when the keys went somewhere else since.
    pub fn give(
        cx: &mut App,
        paste: u64,
        text: Option<String>,
        sends: bool,
        lost: impl FnOnce(String, &mut App) + 'static,
    ) {
        let text = text.filter(|text| !text.is_empty());
        let backend = cx.backend_as::<GpuiBackend>().cloned();
        let field = HELD.with_borrow(|held| held.as_ref().filter(|held| held.paste == paste).map(|h| h.field.clone()));
        let app = backend.and_then(|backend| Some((backend.clone(), backend.async_app()?)));
        let (Some((backend, app)), Some(field)) = (app, field) else {
            let text = text.unwrap_or_default() + &typed(paste);
            if !text.is_empty() {
                nd::system::spawn(async {}, move |(), cx| lost(text, cx));
            }
            return;
        };
        app.spawn(async move |cx| {
            let here = field.window.update(cx, |_, window, cx| window.focused(cx) == field.focus);
            if !here.unwrap_or(false) {
                let text = text.unwrap_or_default() + &typed(paste);
                if !text.is_empty() {
                    backend.defer(move |cx| lost(text, cx));
                }
                return;
            }
            // The platform's own way to give a key's text to the field, which is one edit to undo.
            let mut next =
                text.map(|text| Keystroke { modifiers: Default::default(), key: "paste".into(), key_char: Some(text) });
            while let Some(ks) = next.take().or_else(|| next_held(paste)) {
                if ks.key == "enter" && !ks.modifiers.shift && !sends {
                    continue;
                }
                passing(paste, true);
                // Drawn before each, as GPUI does: Return can clear the field for what follows.
                let there = field.window.update(cx, |_, window, cx| {
                    window.draw(cx).clear(cx);
                    window.dispatch_keystroke(ks, cx);
                    window.refresh();
                });
                passing(paste, false);
                if there.is_err() {
                    break;
                }
            }
            typed(paste);
        })
        .detach();
    }

    fn next_held(paste: u64) -> Option<Keystroke> {
        HELD.with_borrow_mut(|held| held.as_mut().filter(|held| held.paste == paste)?.keys.pop_front())
    }

    fn passing(paste: u64, passing: bool) {
        HELD.with_borrow_mut(|held| {
            if let Some(held) = held.as_mut().filter(|held| held.paste == paste) {
                held.passing = passing;
            }
        });
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn keys_without_text_are_not_held() {
            let key = |key: &str| Keystroke { modifiers: Default::default(), key: key.into(), key_char: None };
            for alone in ["control", "shift", "alt", "caps_lock", "multi_key", "escape"] {
                assert!(!can_wait(&key(alone)), "{alone}");
            }
            for held in ["enter", "tab", "space", "backspace", "left", "home"] {
                assert!(can_wait(&key(held)), "{held}");
            }
            assert!(can_wait(&Keystroke { key_char: Some("a".into()), ..key("a") }));
            assert!(can_wait(&Keystroke::parse("ctrl-a").unwrap()));
        }
    }
}
