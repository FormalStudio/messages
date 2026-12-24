//! The reactions a message is offered: the quick ones in its menu, and what choosing one, or one
//! from the picker of every emoji, does.

use std::collections::HashMap;

use messages_core::{Message, Tapback, TapbackKind, quick_reactions, tapback_glyph};
use nd::components::MenuButtonFace;
use nd::prelude::*;

use crate::actions::*;

/// `glyph` with the selector that asks for the colour form, which a platform's own picker leaves out.
fn whole(glyph: &str) -> &str {
    emojis::get(glyph).map_or(glyph, |emoji| emoji.as_str())
}

/// `glyph` as the action that puts it on that part of the message.
pub fn put(at: &MessageRef, part: u32, glyph: &str) -> React {
    let (kind, emoji) = TapbackKind::for_emoji(whole(glyph));
    React { at: at.clone(), kind, emoji, part, remove: false }
}

fn take_off(at: &MessageRef, there: &Tapback) -> React {
    // The kind it came with: a server can hold a named one's glyph as an emoji.
    React { at: at.clone(), kind: there.kind, emoji: there.emoji.clone(), part: there.part, remove: true }
}

fn mine(message: &Message, part: u32) -> Option<&Tapback> {
    message.tapbacks.iter().find(|t| t.from_me && t.part == part)
}

/// The picker of every emoji, in place of the menu it was chosen from: on the reaction of mine
/// that is there, which picking it again takes off, and with the ones used most first.
pub fn open_picker(
    at: &MessageRef,
    message: &Message,
    part: u32,
    counts: &HashMap<String, u32>,
    window: &Window,
    cx: &mut App,
) {
    let there = mine(message, part).cloned();
    let selected = there.as_ref().map(|t| SharedString::from(glyph_of(t).to_owned()));
    let (id, at) = (window.id(), at.clone());
    emoji_picker_at_menu().selected(selected).recents(by_use(counts)).open(window, cx, move |picked, cx| {
        let Some(glyph) = picked else { return };
        cx.dispatch_action(id, &picked_on(&at, there.as_ref(), part, &glyph));
    });
}

fn glyph_of(tapback: &Tapback) -> &str {
    whole(tapback_glyph(tapback.kind, tapback.emoji.as_deref()))
}

/// What picking `glyph` does where `there` is on the message already: the same one comes off.
fn picked_on(at: &MessageRef, there: Option<&Tapback>, part: u32, glyph: &str) -> React {
    match there {
        Some(there) if glyph_of(there) == whole(glyph) => take_off(at, there),
        _ => put(at, part, glyph),
    }
}

/// What was used, most first.
fn by_use(counts: &HashMap<String, u32>) -> Vec<String> {
    let mut used: Vec<(&String, u32)> = counts.iter().map(|(glyph, count)| (glyph, *count)).collect();
    used.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    used.into_iter().map(|(glyph, _)| glyph.clone()).collect()
}

fn name_of(glyph: &str) -> &'static str {
    match TapbackKind::for_emoji(glyph).0 {
        TapbackKind::Emoji => emojis::get(glyph).map_or("Emoji", |emoji| emoji.name()),
        kind => crate::message::tapback_name(kind),
    }
}

/// The quick reactions for that part of the message, the ones used most first. The one of mine
/// that is there is filled, and choosing it takes it off. With `any_emoji` a button for the rest
/// comes last.
pub fn quick(
    at: &MessageRef,
    message: &Message,
    part: u32,
    counts: &HashMap<String, u32>,
    any_emoji: bool,
) -> Vec<MenuButton> {
    let mine = mine(message, part);
    let there = mine.map(|t| tapback_glyph(t.kind, t.emoji.as_deref()));
    let mut buttons: Vec<MenuButton> = quick_reactions(counts, any_emoji, there)
        .into_iter()
        .map(|glyph| {
            let on = there == Some(glyph.as_str());
            let react = match mine.filter(|_| on) {
                Some(t) => take_off(at, t),
                None => put(at, part, &glyph),
            };
            MenuButton::emoji(name_of(&glyph), glyph, react).selected(on)
        })
        .collect();
    if any_emoji {
        buttons.push(MenuButton::icon("More Reactions", Icon::Ellipsis, OpenEmoji { at: at.clone(), part }));
    }
    buttons
}

/// `button` as a titled row, for a menu that holds nothing else.
pub fn as_item(button: MenuButton) -> MenuItem {
    let label = match &button.face {
        MenuButtonFace::Emoji(emoji) => format!("{emoji} {}", button.label).into(),
        MenuButtonFace::Icon(_) => button.label,
    };
    let checked = button.selected;
    MenuItem::Action {
        label,
        action: button.action,
        icon: None,
        image: None,
        destructive: false,
        enabled: button.enabled,
        checked,
        radio: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> MessageRef {
        MessageRef { chat: "chat".into(), message: "message".into() }
    }

    fn does(button: &MenuButton) -> &React {
        (*button.action).as_any().downcast_ref().expect("a reaction")
    }

    fn mine(kind: TapbackKind, emoji: Option<&str>, part: u32) -> Message {
        let emoji = emoji.map(str::to_owned);
        let tapback = Tapback { guid: "t".into(), kind, emoji, from_me: true, sender: None, part };
        Message { tapbacks: vec![tapback], ..Message::default() }
    }

    #[test]
    fn the_most_used_come_first_and_the_one_there_comes_off() {
        let counts = HashMap::from([("\u{1F525}".to_owned(), 3), ("\u{1F602}".to_owned(), 5)]);
        let message = mine(TapbackKind::Emoji, Some("\u{1F525}"), 1);
        let row = quick(&at(), &message, 1, &counts, true);
        let labels: Vec<&str> = row.iter().map(|button| &*button.label).collect();
        assert_eq!(labels, ["Laugh", "fire", "Love", "Like", "Dislike", "Emphasize", "More Reactions"]);
        let on: Vec<Option<bool>> = row.iter().map(|button| button.selected).collect();
        assert_eq!(on, [Some(false), Some(true), Some(false), Some(false), Some(false), Some(false), None]);
        assert!(does(&row[1]).remove && !does(&row[0]).remove);
        assert!(row[..6].iter().all(|button| does(button).part == 1));
        let other = quick(&at(), &message, 0, &counts, true);
        assert!(other.iter().all(|button| button.selected != Some(true)), "it is on another part");
    }

    #[test]
    fn the_picker_lists_what_was_used_most_first() {
        let counts = [("\u{1F525}", 3), ("\u{1F602}", 5), ("\u{1F389}", 3)];
        let counts = counts.map(|(glyph, count)| (glyph.to_owned(), count)).into();
        assert_eq!(by_use(&counts), ["\u{1F602}", "\u{1F389}", "\u{1F525}"]);
    }

    #[test]
    fn without_any_emoji_only_the_named_ones_are_offered() {
        let counts = HashMap::from([("\u{1F525}".to_owned(), 3)]);
        let row = quick(&at(), &Message::default(), 0, &counts, false);
        assert_eq!(row.len(), 6);
        assert!(row.iter().all(|button| does(button).kind != TapbackKind::Emoji));
    }

    #[test]
    fn a_named_glyph_held_as_an_emoji_comes_off_as_one() {
        let message = mine(TapbackKind::Emoji, Some("\u{1F44D}"), 0);
        let row = quick(&at(), &message, 0, &HashMap::new(), true);
        let like = does(row.iter().find(|button| button.selected == Some(true)).unwrap());
        assert_eq!((like.kind, like.emoji.as_deref(), like.remove), (TapbackKind::Emoji, Some("\u{1F44D}"), true));
    }

    #[test]
    fn picking_the_one_there_takes_it_off_with_or_without_its_selector() {
        let heart = mine(TapbackKind::Love, None, 0);
        let held_bare = mine(TapbackKind::Emoji, Some("\u{2764}"), 0);
        for glyph in ["\u{2764}", "\u{2764}\u{FE0F}"] {
            let off = picked_on(&at(), heart.tapbacks.first(), 0, glyph);
            assert_eq!((off.kind, off.emoji.as_deref(), off.remove), (TapbackKind::Love, None, true), "{glyph:?}");
            let off = picked_on(&at(), held_bare.tapbacks.first(), 0, glyph);
            assert_eq!((off.kind, off.emoji.as_deref(), off.remove), (TapbackKind::Emoji, Some("\u{2764}"), true));
        }
        let other = picked_on(&at(), heart.tapbacks.first(), 0, "\u{1F44D}");
        assert_eq!((other.kind, other.remove), (TapbackKind::Like, false));
        assert!(!picked_on(&at(), None, 0, "\u{2764}").remove);
    }

    #[test]
    fn a_picked_emoji_is_the_tapback_it_looks_like() {
        for (glyph, kind, emoji) in [
            ("\u{2764}", TapbackKind::Love, None),
            ("\u{2764}\u{FE0F}", TapbackKind::Love, None),
            ("\u{1F44D}", TapbackKind::Like, None),
            ("\u{1F44D}\u{1F3FD}", TapbackKind::Emoji, Some("\u{1F44D}\u{1F3FD}")),
            ("\u{1F389}", TapbackKind::Emoji, Some("\u{1F389}")),
        ] {
            let react = put(&at(), 0, glyph);
            assert_eq!((react.kind, react.emoji.as_deref(), react.remove), (kind, emoji, false), "{glyph}");
        }
    }
}
