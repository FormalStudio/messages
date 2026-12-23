//! What opens over a message: the quick reactions on their own, its context menu with them on
//! top, and the picker of every emoji. nd's menus hold no row of buttons, so where they are drawn
//! (Linux, Windows) this draws the message's menu; macOS keeps its own, with a React submenu.

use emojis::{Emoji, EmojiVersion, Group, SkinTone};
use messages_core::{TapbackKind, tapback_glyph};
use nd::core::semantic::Role;
use nd::prelude::*;
use nd::theme::Preset;

use crate::actions::*;
use crate::ui;

/// The platform shows the message's menu itself.
pub const PLATFORM_MENU: bool = cfg!(target_os = "macos");

const CELL: f32 = 36.;
const COLUMNS: usize = 8;
const ROWS: usize = 6;
const GRID_WIDTH: f32 = CELL * COLUMNS as f32;
/// How many of the most used emoji the picker's first tab shows.
const FREQUENT: usize = 32;
/// The newest emoji the platforms' colour fonts draw; later ones show as boxes.
const NEWEST: EmojiVersion = EmojiVersion::new(16, 0);

const GROUPS: [(Group, &str, Icon); 9] = [
    (Group::SmileysAndEmotion, "Smileys & Emotion", Icon::Smile),
    (Group::PeopleAndBody, "People & Body", Icon::Hand),
    (Group::AnimalsAndNature, "Animals & Nature", Icon::PawPrint),
    (Group::FoodAndDrink, "Food & Drink", Icon::Utensils),
    (Group::TravelAndPlaces, "Travel & Places", Icon::Car),
    (Group::Activities, "Activities", Icon::PartyPopper),
    (Group::Objects, "Objects", Icon::Lightbulb),
    (Group::Symbols, "Symbols", Icon::Heart),
    (Group::Flags, "Flags", Icon::Flag),
];
const TAB_WIDTH: f32 = GRID_WIDTH / (GROUPS.len() + 1) as f32;

/// `glyph` as the action that puts it on the message, or takes it back when it is there.
pub fn react(at: &MessageRef, glyph: &str) -> React {
    let (kind, emoji) = TapbackKind::for_emoji(glyph);
    React { at: at.clone(), kind, emoji }
}

pub fn name_of(glyph: &str) -> &'static str {
    match TapbackKind::for_emoji(glyph).0 {
        TapbackKind::Emoji => emojis::get(glyph).map_or("Emoji", |emoji| emoji.name()),
        kind => crate::message::tapback_name(kind),
    }
}

/// The lowercase words of a name or a search, split at anything not a letter or digit.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// How well an emoji matches a search, best first: its whole name, a whole shortcode, the start of
/// its name, words of its name, words of its shortcodes.
fn rank(emoji: &Emoji, query: &str, terms: &[String]) -> Option<u8> {
    let name = emoji.name().to_lowercase();
    let covers = |have: &[String]| !terms.is_empty() && terms.iter().all(|t| have.iter().any(|w| w.starts_with(t)));
    if name == query {
        Some(0)
    } else if emoji.shortcodes().any(|code| code == query) {
        Some(1)
    } else if name.starts_with(query) {
        Some(2)
    } else if covers(&words(&name)) {
        Some(3)
    } else {
        covers(&emoji.shortcodes().flat_map(words).collect::<Vec<_>>()).then_some(4)
    }
}

pub fn search(query: &str) -> Vec<&'static str> {
    let query = query.trim().to_lowercase();
    if let Some(emoji) = emojis::get(&query) {
        return vec![emoji.as_str()];
    }
    let terms = words(&query);
    let mut found: Vec<(u8, &'static str)> = emojis::iter()
        .filter(|emoji| emoji.emoji_version() <= NEWEST)
        .filter(|emoji| emoji.skin_tone().is_none_or(|tone| tone == SkinTone::Default))
        .filter_map(|emoji| Some((rank(emoji, &query, &terms)?, emoji.as_str())))
        .collect();
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, glyph)| glyph).collect()
}

/// `items` without the separators that lead, trail or double.
fn tidy(items: Vec<MenuItem>) -> Vec<MenuItem> {
    let mut out: Vec<MenuItem> = Vec::with_capacity(items.len());
    for item in items {
        if !matches!(item, MenuItem::Separator) || !matches!(out.last(), None | Some(MenuItem::Separator)) {
            out.push(item);
        }
    }
    out.pop_if(|item| matches!(item, MenuItem::Separator));
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    /// The quick reactions on their own.
    Quick,
    Menu,
    /// A submenu of the menu, by its index.
    Submenu(usize),
    Emoji,
}

/// What the keys or the pointer are on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hot {
    /// The n-th quick reaction; one past the last is the button for the rest.
    Quick(usize),
    Item(usize),
    Back,
}

/// The reactions and the menu of one message, as they were when it opened.
pub struct Offer {
    pub at: MessageRef,
    pub quick: Vec<String>,
    pub mine: Option<String>,
    pub any_emoji: bool,
    pub items: Vec<MenuItem>,
    /// The emoji used most, first.
    pub frequent: Vec<String>,
}

pub struct MessagePopup {
    offer: Offer,
    page: Page,
    hot: Option<Hot>,
    /// The page that was given the focus last.
    focused: Option<Page>,
    query: SharedString,
    /// The picker's tab: the emoji used most, then `GROUPS`.
    tab: usize,
    shown: Vec<String>,
    /// The emoji Return picks.
    marked: Option<usize>,
    grid: ListState<String>,
}

impl MessagePopup {
    pub fn new(mut offer: Offer, page: Page, cx: &mut Context<Self>) -> Self {
        offer.items = tidy(offer.items);
        offer.frequent.truncate(FREQUENT);
        let mut this = Self {
            tab: usize::from(offer.frequent.is_empty()),
            offer,
            page,
            hot: None,
            focused: None,
            query: SharedString::default(),
            shown: Vec::new(),
            marked: None,
            grid: ListState::new(cx),
        };
        this.list(cx);
        this
    }

    /// Fills the grid with what the search or the tab holds.
    fn list(&mut self, cx: &mut Context<Self>) {
        let searching = !self.query.trim().is_empty();
        self.shown = if searching {
            search(&self.query).into_iter().map(str::to_owned).collect()
        } else if self.tab == 0 {
            self.offer.frequent.clone()
        } else {
            let all = GROUPS[self.tab - 1].0.emojis();
            all.filter(|emoji| emoji.emoji_version() <= NEWEST).map(|emoji| emoji.as_str().to_owned()).collect()
        };
        self.marked = (searching && !self.shown.is_empty()).then_some(0);
        self.grid.set_items(self.shown.clone(), cx);
        self.grid.scroll_to_top(cx);
        cx.notify();
    }

    fn turn_to(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.hot = None;
        cx.notify();
    }

    fn items(&self) -> &[MenuItem] {
        match self.page {
            Page::Menu => &self.offer.items,
            Page::Submenu(at) => match self.offer.items.get(at) {
                Some(MenuItem::Submenu(menu)) => &menu.items,
                _ => &[],
            },
            Page::Quick | Page::Emoji => &[],
        }
    }

    /// Up and Down go through the rows, around the ends; the quick reactions are one of them.
    fn step_row(&mut self, down: bool, cx: &mut Context<Self>) {
        if self.page == Page::Emoji {
            return self.mark(if down { COLUMNS as isize } else { -(COLUMNS as isize) }, cx);
        }
        let mut stops = Vec::new();
        match self.page {
            Page::Submenu(_) => stops.push(Hot::Back),
            _ if !self.offer.quick.is_empty() => stops.push(Hot::Quick(0)),
            _ => {}
        }
        stops.extend(self.items().iter().enumerate().filter_map(|(at, item)| match item {
            MenuItem::Action { enabled: true, .. } | MenuItem::Submenu(_) => Some(Hot::Item(at)),
            _ => None,
        }));
        if stops.is_empty() {
            return;
        }
        let on = self.hot.map(|hot| if matches!(hot, Hot::Quick(_)) { Hot::Quick(0) } else { hot });
        let next = match on.and_then(|hot| stops.iter().position(|stop| *stop == hot)) {
            Some(at) if down => (at + 1) % stops.len(),
            Some(at) => (at + stops.len() - 1) % stops.len(),
            None if down => 0,
            None => stops.len() - 1,
        };
        self.hot = Some(stops[next]);
        cx.notify();
    }

    fn step_column(&mut self, right: bool, cx: &mut Context<Self>) {
        match (self.page, self.hot) {
            // Without a marked emoji the arrows stay the search field's.
            (Page::Emoji, _) if self.marked.is_none() => cx.propagate(),
            (Page::Emoji, _) => self.mark(if right { 1 } else { -1 }, cx),
            (Page::Submenu(_), _) if !right => self.turn_to(Page::Menu, cx),
            (Page::Menu, Some(Hot::Item(at))) if right && matches!(self.offer.items[at], MenuItem::Submenu(_)) => {
                self.turn_to(Page::Submenu(at), cx);
            }
            (Page::Quick | Page::Menu, None | Some(Hot::Quick(_))) if !self.offer.quick.is_empty() => {
                let count = self.offer.quick.len() + usize::from(self.offer.any_emoji);
                let next = match self.hot {
                    Some(Hot::Quick(at)) if right => (at + 1) % count,
                    Some(Hot::Quick(at)) => (at + count - 1) % count,
                    _ if right => 0,
                    _ => count - 1,
                };
                self.hot = Some(Hot::Quick(next));
                cx.notify();
            }
            _ => {}
        }
    }

    fn mark(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(last) = self.shown.len().checked_sub(1) else { return };
        let next = match self.marked {
            Some(at) => at.saturating_add_signed(by).min(last),
            None => 0,
        };
        for at in [self.marked.replace(next), Some(next)].into_iter().flatten() {
            self.grid.invalidate(&self.shown[at], cx);
        }
        self.grid.scroll_to(self.shown[next].clone(), Align::Nearest, px(0.), cx);
        cx.notify();
    }

    fn pick(&mut self, hot: Hot, window: &mut Window, cx: &mut Context<Self>) {
        match hot {
            Hot::Back => self.turn_to(Page::Menu, cx),
            Hot::Quick(at) => match self.offer.quick.get(at) {
                Some(glyph) => finish(window, cx, Box::new(react(&self.offer.at, glyph))),
                None => self.turn_to(Page::Emoji, cx),
            },
            Hot::Item(at) => match self.items().get(at) {
                Some(MenuItem::Action { action, enabled: true, .. }) => finish(window, cx, action.boxed_clone()),
                Some(MenuItem::Submenu(_)) => self.turn_to(Page::Submenu(at), cx),
                _ => {}
            },
        }
    }

    fn pick_marked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(glyph) = self.marked.and_then(|at| self.shown.get(at)) {
            finish(window, cx, Box::new(react(&self.offer.at, glyph)));
        }
    }

    /// An element that lights up under the pointer or the keys and picks `hot` on a tap.
    fn target(&self, hot: Hot, el: Div, theme: &Theme, cx: &mut Context<Self>) -> Div {
        el.when(self.hot == Some(hot), |el| el.bg(theme.hover(theme.surface.overlay)))
            .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                let next = if *over { Some(hot) } else { this.hot.filter(|at| *at != hot) };
                if this.hot != next {
                    this.hot = next;
                    cx.notify();
                }
            }))
            .on_tap(cx.listener(move |this, _: &TapEvent, window, cx| this.pick(hot, window, cx)))
    }

    fn quick_row(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let round = || div().size(px(CELL)).flex_none().flex().items_center().justify_center().rounded_full();
        let cells: Vec<Div> = self
            .offer
            .quick
            .iter()
            .enumerate()
            .map(|(at, glyph)| {
                let mine = self.offer.mine.as_ref() == Some(glyph);
                let id = match TapbackKind::for_emoji(glyph).0 {
                    TapbackKind::Emoji => format!("tapback-{glyph}"),
                    kind => format!("tapback-{}", kind.as_str()),
                };
                self.target(Hot::Quick(at), round(), theme, cx)
                    .id(id)
                    .role(Role::Button, name_of(glyph))
                    .when(mine, |cell| cell.bg(theme.accent_fill))
                    .child(text(glyph.clone()).text_size(px(20.)))
            })
            .collect();
        let more = self.offer.any_emoji.then(|| {
            self.target(Hot::Quick(self.offer.quick.len()), round(), theme, cx)
                .id("tapback-more")
                .role(Role::Button, "More Reactions")
                .child(icon(Icon::Ellipsis, 18.).text_color(theme.text.secondary))
        });
        h_flex().id("quick-reactions").w_full().justify_between().gap_1().children(cells).children(more)
    }

    fn row(&self, hot: Hot, name: &str, enabled: bool, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let adwaita = theme.preset == Preset::Adwaita;
        let row = h_flex()
            .w_full()
            .h(px(if adwaita { 32. } else { 28. }))
            .px(px(if adwaita { 12. } else { 11. }))
            .gap_2()
            .rounded(if adwaita { theme.radius.lg } else { theme.radius.md });
        let row = if enabled { self.target(hot, row, theme, cx) } else { row };
        let ink = if enabled { theme.text.primary } else { theme.text.secondary };
        row.id(format!("menu-{}", words(name).join("-")))
            .role(Role::MenuItem, name.to_owned())
            .child(div().flex_1().min_w_0().child(text(name.to_owned()).text_color(ink).truncate()))
    }

    fn menu(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let line = || div().w_full().h(px(1.)).my(px(5.)).bg(theme.separator).into_any_element();
        let mut rows: Vec<AnyElement> = Vec::new();
        match self.page {
            Page::Submenu(at) => {
                if let Some(MenuItem::Submenu(menu)) = self.offer.items.get(at) {
                    let back = icon(Icon::ChevronLeft, 16.).text_color(theme.text.secondary);
                    let row = h_flex()
                        .w_full()
                        .gap_1()
                        .child(back)
                        .child(text(menu.title.clone()).font_weight(FontWeight::SEMIBOLD));
                    let row = row.h(px(32.)).px(px(8.)).rounded(theme.radius.lg);
                    let row = self.target(Hot::Back, row, theme, cx).id("menu-back").role(Role::MenuItem, "Back");
                    rows.push(row.into_any_element());
                    rows.push(line());
                }
            }
            _ if !self.offer.quick.is_empty() => {
                rows.push(self.quick_row(theme, cx).into_any_element());
                rows.push(line());
            }
            _ => {}
        }
        for (at, item) in self.items().iter().enumerate() {
            rows.push(match item {
                MenuItem::Action { label, enabled, .. } => {
                    self.row(Hot::Item(at), label, *enabled, theme, cx).into_any_element()
                }
                MenuItem::Submenu(menu) => self
                    .row(Hot::Item(at), &menu.title, true, theme, cx)
                    .child(icon(Icon::ChevronRight, 16.).text_color(theme.text.secondary))
                    .into_any_element(),
                MenuItem::Separator => line(),
                MenuItem::Role(_) => continue,
            });
        }
        v_flex().w(px(GRID_WIDTH)).children(rows)
    }

    fn cell(&mut self, glyph: String, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let marked = self.marked.is_some_and(|at| self.shown.get(at) == Some(&glyph));
        let mine = self.offer.mine.as_ref() == Some(&glyph);
        let lit = theme.hover(theme.surface.overlay);
        let action = react(&self.offer.at, &glyph);
        div()
            .id(format!("emoji-{glyph}"))
            .role(Role::Button, name_of(&glyph))
            .size(px(CELL))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme.radius.lg)
            .when(marked, |cell| cell.bg(lit))
            .when(mine, |cell| cell.bg(theme.accent_fill))
            .hover(move |style| style.bg(lit))
            .on_tap(move |_, window, cx| finish(window, cx, action.boxed_clone()))
            .child(text(glyph).text_size(px(22.)))
            .into_any_element()
    }

    fn tabs(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let searching = !self.query.trim().is_empty();
        let all = std::iter::once(("Frequently Used", Icon::Clock)).chain(GROUPS.map(|(_, name, icon)| (name, icon)));
        let buttons = all.enumerate().map(|(at, (name, glyph))| {
            let active = at == self.tab && !searching;
            let ink = if active { theme.text.primary } else { theme.text.secondary };
            div()
                .id(format!("emoji-tab-{at}"))
                .role(Role::Tab, name)
                .w(px(TAB_WIDTH))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .on_tap(cx.listener(move |this, _: &TapEvent, _, cx| {
                    this.query = SharedString::default();
                    this.tab = at;
                    this.list(cx);
                }))
                .child(icon(glyph, 16.).text_color(ink))
        });
        let buttons: Vec<Div> = buttons.collect();
        let slider = div()
            .absolute()
            .top_0()
            .left_0()
            .w(px(TAB_WIDTH))
            .h_full()
            .rounded(theme.radius.lg)
            .bg(theme.hover(theme.surface.overlay))
            .opacity(if searching { 0. } else { 1. })
            .offset(px(self.tab as f32 * TAB_WIDTH), px(0.))
            .animate(Animation::spring(0.3, 1.));
        h_flex().id("emoji-tabs").relative().w(px(GRID_WIDTH)).h(px(30.)).flex_none().child(slider).children(buttons)
    }

    fn picker(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let field = text_field("emoji-search")
            .search()
            .text(self.query.clone())
            .placeholder("Search Emoji")
            .on_change(cx.listener(|this, e: &TextChanged, _, cx| {
                if this.query != e.text {
                    this.query = e.text.clone();
                    this.list(cx);
                }
            }))
            .on_submit(cx.listener(|this, _: &TextSubmitted, window, cx| this.pick_marked(window, cx)));
        let body = if self.shown.is_empty() {
            let none = if self.query.trim().is_empty() { "No Frequent Emoji" } else { "No Emoji Found" };
            v_flex().size_full().items_center().justify_center().child(label(none).secondary()).into_any_element()
        } else {
            grid("emoji-grid", &self.grid, (px(CELL), px(CELL)), cx.processor(Self::cell))
                .gap(px(0.))
                .into_any_element()
        };
        let body = div().w(px(GRID_WIDTH)).h(px(CELL * ROWS as f32)).child(body);
        let tabs = self.tabs(theme, cx);
        let column = v_flex().w(px(GRID_WIDTH)).gap_2().child(field);
        // Windows' own panel has its categories over the emoji, GTK's chooser under them.
        if theme.preset == Preset::Adwaita { column.child(body).child(tabs) } else { column.child(tabs).child(body) }
    }
}

/// Closes what is open over the message, then runs `action`, so the reply it may start has the
/// focus last.
fn finish(window: &Window, cx: &mut App, action: Box<dyn Action>) {
    ui::dispatch(window, cx, CloseTapbacks);
    ui::dispatch_boxed(window, cx, action);
}

impl Render for MessagePopup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focused != Some(self.page) {
            window.focus(if self.page == Page::Emoji { "emoji-search" } else { "message-popup" });
            self.focused = Some(self.page);
        }
        let theme = cx.theme().clone();
        let (inset, content) = match self.page {
            Page::Quick => (4., self.quick_row(&theme, cx)),
            Page::Menu | Page::Submenu(_) => (6., self.menu(&theme, cx)),
            Page::Emoji => (8., self.picker(&theme, cx)),
        };
        div()
            .id("message-popup")
            .key_context("MessagePopup")
            .focusable()
            .p(px(inset))
            .on_action(cx.listener(|this, _: &PopupUp, _, cx| this.step_row(false, cx)))
            .on_action(cx.listener(|this, _: &PopupDown, _, cx| this.step_row(true, cx)))
            .on_action(cx.listener(|this, _: &PopupLeft, _, cx| this.step_column(false, cx)))
            .on_action(cx.listener(|this, _: &PopupRight, _, cx| this.step_column(true, cx)))
            .on_action(cx.listener(|this, _: &PopupPick, window, cx| {
                if this.page == Page::Emoji {
                    // The search field's own Return picks.
                    cx.propagate();
                } else if let Some(hot) = this.hot {
                    this.pick(hot, window, cx);
                }
            }))
            .child(content)
    }
}

/// The glyph of my reaction on the message.
pub fn mine(message: &messages_core::Message) -> Option<String> {
    message.tapbacks.iter().find(|t| t.from_me).map(|t| tapback_glyph(t.kind, t.emoji.as_deref()).to_owned())
}

/// The emoji of `counts`, the ones used most first.
pub fn by_use(counts: &std::collections::HashMap<String, u32>) -> Vec<String> {
    let mut used: Vec<(&String, &u32)> = counts.iter().collect();
    used.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    used.into_iter().map(|(glyph, _)| glyph.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_finds_names_words_shortcodes_and_the_emoji_itself() {
        assert_eq!(search("cat").first(), Some(&"\u{1F408}"));
        assert!(search("up thumbs").contains(&"\u{1F44D}"));
        assert_eq!(search("+1").first(), Some(&"\u{1F44D}"));
        assert!(search("tada").contains(&"\u{1F389}"));
        assert_eq!(search("\u{1F525}"), ["\u{1F525}"]);
        assert!(search("zzqx").is_empty());
    }

    #[test]
    fn the_most_used_emoji_come_first() {
        let counts = [("a", 1), ("c", 4), ("b", 4)].map(|(glyph, n)| (glyph.to_owned(), n)).into();
        assert_eq!(by_use(&counts), ["b", "c", "a"]);
    }

    #[test]
    fn a_menu_has_no_separator_at_its_ends_or_beside_another() {
        let line = MenuItem::separator;
        let item = || MenuItem::action("Copy", CloseTapbacks);
        let kept = tidy(vec![line(), item(), line(), line(), item(), line()]);
        let lines: Vec<bool> = kept.iter().map(|item| matches!(item, MenuItem::Separator)).collect();
        assert_eq!(lines, [false, true, false]);
    }
}
