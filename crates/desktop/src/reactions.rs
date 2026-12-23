//! What opens over a message: the quick reactions on their own, its context menu with them on
//! top, and the picker of every emoji. nd's menus hold no row of buttons, so where they are drawn
//! (Linux, Windows) this draws the message's menu; macOS keeps its own, with a React submenu.

use emojis::{Emoji, EmojiVersion, Group, SkinTone};
use messages_core::{TapbackKind, tapback_glyph};
use nd::core::semantic::Role;
use nd::prelude::*;
use nd::theme::Preset;
use nd_ui::Scope;
use nd_ui::semantics::Semantics;

use crate::actions::*;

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

/// `glyph` as the action that puts it on that part of the message, or takes it off when it is
/// `mine`, the reaction that is there.
pub fn react(at: &MessageRef, part: u32, mine: Option<&str>, glyph: &str) -> React {
    let (kind, emoji) = TapbackKind::for_emoji(glyph);
    React { at: at.clone(), kind, emoji, part, remove: mine == Some(glyph) }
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

/// What the keys or the pointer are on, which has the focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hot {
    /// The n-th quick reaction; one past the last is the button for the rest.
    Quick(usize),
    Item(usize),
    Back,
    /// A tab of the picker.
    Tab(usize),
    /// An emoji of the picker's grid.
    Emoji(usize),
}

/// The reactions and the menu of one message, as they were when it opened.
pub struct Offer {
    pub at: MessageRef,
    /// The part of the message a reaction goes on, and the one of mine that is there.
    pub part: u32,
    pub mine: Option<String>,
    pub quick: Vec<String>,
    pub any_emoji: bool,
    pub items: Vec<MenuItem>,
    /// The emoji used most, first.
    pub frequent: Vec<String>,
}

impl Offer {
    fn react(&self, glyph: &str) -> Box<dyn Action> {
        Box::new(react(&self.at, self.part, self.mine.as_deref(), glyph))
    }
}

pub struct MessagePopup {
    offer: Offer,
    page: Page,
    /// `None` while the popup itself, or the picker's search field, has the focus.
    hot: Option<Hot>,
    /// The keys put `hot` where it is, so it shows a ring.
    keyed: bool,
    /// The page that was given the focus last.
    focused: Option<Page>,
    query: SharedString,
    /// The picker's tab: the emoji used most, then `GROUPS`.
    tab: usize,
    shown: Vec<String>,
    /// A look at whether the focus went with a cell that scrolled away is on its way.
    checking: bool,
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
            keyed: false,
            focused: None,
            query: SharedString::default(),
            shown: Vec::new(),
            checking: false,
            grid: ListState::new(cx),
        };
        this.list(cx);
        this
    }

    fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// Fills the grid with what the search or the tab holds.
    fn list(&mut self, cx: &mut Context<Self>) {
        self.shown = if self.searching() {
            search(&self.query).into_iter().map(str::to_owned).collect()
        } else if self.tab == 0 {
            self.offer.frequent.clone()
        } else {
            let all = GROUPS[self.tab - 1].0.emojis();
            all.filter(|emoji| emoji.emoji_version() <= NEWEST).map(|emoji| emoji.as_str().to_owned()).collect()
        };
        self.hot = self.hot.filter(|hot| !matches!(hot, Hot::Emoji(_)));
        self.grid.set_items(self.shown.clone(), cx);
        self.grid.scroll_to_top(cx);
        cx.notify();
    }

    fn turn_to(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.hot = None;
        cx.notify();
    }

    fn id_of(&self, hot: Hot) -> String {
        match hot {
            Hot::Quick(at) => match self.offer.quick.get(at).map(|glyph| (glyph, TapbackKind::for_emoji(glyph).0)) {
                Some((glyph, TapbackKind::Emoji)) => format!("tapback-{glyph}"),
                Some((_, kind)) => format!("tapback-{}", kind.as_str()),
                None => "tapback-more".to_owned(),
            },
            Hot::Item(at) => {
                let id = |item: &MenuItem| match item {
                    MenuItem::Action { label, .. } => words(label).join("-"),
                    MenuItem::Submenu(menu) => words(&menu.title).join("-"),
                    _ => String::new(),
                };
                let items = self.items();
                let own = items.get(at).map(id).unwrap_or_default();
                // Two links to one site have one name.
                let again = items.iter().take(at).any(|item| id(item) == own);
                if again { format!("menu-{own}-{at}") } else { format!("menu-{own}") }
            }
            Hot::Back => "menu-back".to_owned(),
            Hot::Tab(at) => format!("emoji-tab-{at}"),
            Hot::Emoji(at) => format!("emoji-{}", self.shown.get(at).map_or("", String::as_str)),
        }
    }

    /// Moves the focus to `hot`, or back to the page for `None`.
    fn go(&mut self, hot: Option<Hot>, keyed: bool, window: &mut Window, cx: &mut Context<Self>) {
        for at in [self.hot, hot].into_iter().flatten().filter_map(|hot| match hot {
            Hot::Emoji(at) => Some(at),
            _ => None,
        }) {
            if let Some(glyph) = self.shown.get(at) {
                self.grid.invalidate(glyph, cx);
            }
        }
        // The best match is marked only while the search field has the focus.
        if let Some(best) = self.shown.first().filter(|_| self.searching()) {
            self.grid.invalidate(best, cx);
        }
        (self.hot, self.keyed) = (hot, keyed);
        match hot {
            // A cell takes the focus itself once it is there: it can still be scrolled out of view.
            Some(Hot::Emoji(at)) => {
                self.grid.jump_to(self.shown[at].clone(), Align::Nearest, px(0.), cx);
            }
            Some(hot) => window.focus(self.id_of(hot)),
            None => window.focus(self.home()),
        }
        cx.notify();
    }

    /// What has the focus while nothing on the page does.
    fn home(&self) -> &'static str {
        if self.page == Page::Emoji { "emoji-search" } else { "message-popup" }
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
    fn step_row(&mut self, down: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.page == Page::Emoji {
            return match self.hot {
                Some(Hot::Emoji(at)) if !down && at < COLUMNS => self.go(None, true, window, cx),
                Some(Hot::Emoji(at)) => {
                    let next = if down { (at + COLUMNS).min(self.shown.len() - 1) } else { at - COLUMNS };
                    self.go(Some(Hot::Emoji(next)), true, window, cx);
                }
                None if down && !self.shown.is_empty() => self.go(Some(Hot::Emoji(0)), true, window, cx),
                None => cx.propagate(),
                _ => {}
            };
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
        let on = self.hot.map(|hot| if matches!(hot, Hot::Quick(_)) { Hot::Quick(0) } else { hot });
        if let Some(next) = beside(&stops, on, down) {
            self.go(Some(next), true, window, cx);
        }
    }

    fn step_column(&mut self, right: bool, window: &mut Window, cx: &mut Context<Self>) {
        match (self.page, self.hot) {
            (Page::Emoji, Some(Hot::Emoji(at))) => {
                let next = if right { (at + 1).min(self.shown.len() - 1) } else { at.saturating_sub(1) };
                self.go(Some(Hot::Emoji(next)), true, window, cx);
            }
            (Page::Emoji, Some(Hot::Tab(at))) => {
                let count = GROUPS.len() + 1;
                let next = if right { (at + 1) % count } else { (at + count - 1) % count };
                self.open_tab(next, cx);
                self.go(Some(Hot::Tab(next)), true, window, cx);
            }
            // The arrows are the search field's own.
            (Page::Emoji, _) => cx.propagate(),
            (Page::Submenu(_), _) if !right => self.turn_to(Page::Menu, cx),
            (Page::Menu, Some(Hot::Item(at))) if right && matches!(self.offer.items[at], MenuItem::Submenu(_)) => {
                self.turn_to(Page::Submenu(at), cx);
            }
            (Page::Quick | Page::Menu, None | Some(Hot::Quick(_))) if !self.offer.quick.is_empty() => {
                let count = self.offer.quick.len() + usize::from(self.offer.any_emoji);
                let stops: Vec<Hot> = (0..count).map(Hot::Quick).collect();
                self.go(beside(&stops, self.hot, right), true, window, cx);
            }
            _ => {}
        }
    }

    /// Tab goes from one part of the picker to the next as they are laid out, and along the
    /// reactions or the rows elsewhere.
    fn step_part(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        match self.page {
            Page::Quick => return self.step_column(on, window, cx),
            Page::Menu | Page::Submenu(_) => return self.step_row(on, window, cx),
            Page::Emoji => {}
        }
        let grid = (!self.shown.is_empty()).then_some(Some(Hot::Emoji(0)));
        let tabs = Some(Some(Hot::Tab(self.tab)));
        let parts = if tabs_below(cx.theme()) { [Some(None), grid, tabs] } else { [Some(None), tabs, grid] };
        let parts: Vec<Option<Hot>> = parts.into_iter().flatten().collect();
        let now = self.hot.map(|hot| if matches!(hot, Hot::Emoji(_)) { Hot::Emoji(0) } else { hot });
        if let Some(next) = beside(&parts, Some(now), on) {
            self.go(next, true, window, cx);
        }
    }

    fn open_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        self.query = SharedString::default();
        self.tab = tab;
        self.list(cx);
    }

    fn pick(&mut self, hot: Hot, window: &mut Window, cx: &mut Context<Self>) {
        match hot {
            Hot::Back => self.turn_to(Page::Menu, cx),
            Hot::Quick(at) => match self.offer.quick.get(at) {
                Some(glyph) => finish(window, self.offer.react(glyph)),
                None => self.turn_to(Page::Emoji, cx),
            },
            Hot::Item(at) => match self.items().get(at) {
                Some(MenuItem::Action { action, enabled: true, .. }) => finish(window, action.boxed_clone()),
                Some(MenuItem::Submenu(_)) => self.turn_to(Page::Submenu(at), cx),
                _ => {}
            },
            Hot::Tab(at) => self.open_tab(at, cx),
            Hot::Emoji(at) => {
                if let Some(glyph) = self.shown.get(at) {
                    finish(window, self.offer.react(glyph));
                }
            }
        }
    }

    /// Gives the popup the focus back when the cell that had it scrolled out of the grid, or no
    /// key would reach it any more.
    fn keep_focus(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !matches!(self.hot, Some(Hot::Emoji(_))) || std::mem::replace(&mut self.checking, true) {
            return;
        }
        let (id, weak) = (window.id(), cx.weak_entity());
        nd::system::spawn(async {}, move |(), cx| {
            let open = weak.update(cx, |this, _| this.checking = false).is_some();
            if open && cx.focused(id).is_none() {
                cx.focus_id(id, "message-popup");
            }
        });
    }

    /// An element that takes the focus, lights up under the pointer or the keys and picks `hot` on
    /// a tap. `on` marks the reaction that is there already.
    fn target(&self, hot: Hot, el: Div, on: bool, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let lit = self.hot == Some(hot);
        let rest = on.then_some(theme.accent_fill);
        let fill = if lit { Some(theme.hover(rest.unwrap_or(theme.surface.overlay))) } else { rest };
        el.id(self.id_of(hot))
            .tab_stop(false)
            .when_some(fill, |el, fill| el.bg(fill))
            .on_hover(cx.listener(move |this, over: &bool, window, cx| {
                if *over && this.hot != Some(hot) {
                    this.go(Some(hot), false, window, cx);
                } else if !*over && this.hot == Some(hot) {
                    this.go(None, false, window, cx);
                }
            }))
            .on_tap(cx.listener(move |this, _: &TapEvent, window, cx| this.pick(hot, window, cx)))
    }

    /// The ring around what the keys are on. On the accent fill the accent's own ring would not show.
    fn ring(&self, hot: Hot, on: bool, theme: &Theme) -> Option<Div> {
        (self.keyed && self.hot == Some(hot)).then(|| {
            let ink = if on { theme.text.primary } else { theme.focus_ring };
            div().absolute().top_0().bottom_0().left_0().right_0().border_2().border_color(ink)
        })
    }

    fn quick_row(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let round =
            || div().relative().size(px(CELL)).flex_none().flex().items_center().justify_center().rounded_full();
        let ring = |hot, on| self.ring(hot, on, theme).map(|ring| ring.rounded_full());
        let cells: Vec<Div> = self
            .offer
            .quick
            .iter()
            .enumerate()
            .map(|(at, glyph)| {
                let mine = self.offer.mine.as_ref() == Some(glyph);
                self.target(Hot::Quick(at), round(), mine, theme, cx)
                    .scope(Scope::new(Semantics::new(Role::Button, name_of(glyph)).checked(mine)))
                    .child(text(glyph.clone()).text_size(px(20.)))
                    .children(ring(Hot::Quick(at), mine))
            })
            .collect();
        let more = self.offer.any_emoji.then(|| {
            let hot = Hot::Quick(self.offer.quick.len());
            self.target(hot, round(), false, theme, cx)
                .role(Role::Button, "More Reactions")
                .child(icon(Icon::Ellipsis, 18.).text_color(theme.text.secondary))
                .children(ring(hot, false))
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
        let row = if enabled { self.target(hot, row, false, theme, cx) } else { row.id(self.id_of(hot)) };
        let ink = if enabled { theme.text.primary } else { theme.text.secondary };
        row.scope(Scope::new(Semantics::new(Role::MenuItem, name).enabled(enabled)))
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
                    let row = self.target(Hot::Back, row, false, theme, cx).role(Role::MenuItem, "Back");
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

    fn cell(&mut self, glyph: String, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let focused = matches!(self.hot, Some(Hot::Emoji(at)) if self.shown.get(at) == Some(&glyph));
        if focused {
            window.focus(format!("emoji-{glyph}"));
        } else {
            self.keep_focus(window, cx);
        }
        // What Return picks from the search field.
        let best = self.hot.is_none() && self.searching() && self.shown.first() == Some(&glyph);
        let mine = self.offer.mine.as_ref() == Some(&glyph);
        let rest = if mine { theme.accent_fill } else { theme.surface.overlay };
        let lit = theme.hover(rest);
        let ring = self.hot.filter(|_| focused).and_then(|hot| self.ring(hot, mine, &theme));
        let action = self.offer.react(&glyph);
        div()
            .id(format!("emoji-{glyph}"))
            .scope(Scope::new(Semantics::new(Role::Button, name_of(&glyph)).checked(mine).selected(best || focused)))
            .tab_stop(false)
            .relative()
            .size(px(CELL))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme.radius.lg)
            .when(mine, |cell| cell.bg(rest))
            .when(focused || best, |cell| cell.bg(lit))
            .hover(move |style| style.bg(lit))
            .on_tap(move |_, window, _| finish(window, action.boxed_clone()))
            .child(text(glyph).text_size(px(22.)))
            .children(ring.map(|ring| ring.rounded(theme.radius.lg)))
            .into_any_element()
    }

    fn tabs(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let searching = self.searching();
        let all = std::iter::once(("Frequently Used", Icon::Clock)).chain(GROUPS.map(|(_, name, icon)| (name, icon)));
        let buttons = all.enumerate().map(|(at, (name, glyph))| {
            let active = at == self.tab && !searching;
            let ink = if active { theme.text.primary } else { theme.text.secondary };
            div()
                .id(format!("emoji-tab-{at}"))
                .scope(Scope::new(Semantics::new(Role::Tab, name).selected(active)))
                .tab_stop(false)
                .relative()
                .w(px(TAB_WIDTH))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .on_tap(cx.listener(move |this, _: &TapEvent, window, cx| {
                    this.open_tab(at, cx);
                    this.go(None, false, window, cx);
                }))
                .child(icon(glyph, 16.).text_color(ink))
                .children(self.ring(Hot::Tab(at), false, theme).map(|ring| ring.rounded(theme.radius.lg)))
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
        h_flex()
            .id("emoji-tabs")
            .role(Role::TabList, "Categories")
            .relative()
            .w(px(GRID_WIDTH))
            .h(px(30.))
            .flex_none()
            .child(slider)
            .children(buttons)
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
            .on_submit(cx.listener(|this, _: &TextSubmitted, window, cx| {
                if this.searching() {
                    this.pick(Hot::Emoji(0), window, cx);
                }
            }));
        let body = if self.shown.is_empty() {
            let none = if self.searching() { "No Emoji Found" } else { "No Frequent Emoji" };
            v_flex().size_full().items_center().justify_center().child(label(none).secondary()).into_any_element()
        } else {
            grid("emoji-grid", &self.grid, (px(CELL), px(CELL)), cx.processor(Self::cell))
                .gap(px(0.))
                .into_any_element()
        };
        let body = div().w(px(GRID_WIDTH)).h(px(CELL * ROWS as f32)).child(body);
        let tabs = self.tabs(theme, cx);
        let column = v_flex().w(px(GRID_WIDTH)).gap_2().child(field);
        if tabs_below(theme) { column.child(body).child(tabs) } else { column.child(tabs).child(body) }
    }
}

/// Windows' own panel has its categories over the emoji, GTK's chooser under them.
fn tabs_below(theme: &Theme) -> bool {
    theme.preset == Preset::Adwaita
}

/// The stop after `on`, or before it, around the ends; the first or the last from none of them.
fn beside<T: Copy + PartialEq>(stops: &[T], on: Option<T>, forward: bool) -> Option<T> {
    let last = stops.len().checked_sub(1)?;
    let next = match on.and_then(|on| stops.iter().position(|stop| *stop == on)) {
        Some(at) if forward => (at + 1) % stops.len(),
        Some(at) => at.checked_sub(1).unwrap_or(last),
        None if forward => 0,
        None => last,
    };
    Some(stops[next])
}

/// Closes what is open over the message, then runs `action`, so the reply it may start has the
/// focus last.
fn finish(window: &Window, action: Box<dyn Action>) {
    let id = window.id();
    // nd drops an action dispatched while a key's own is being handled.
    nd::system::spawn(async {}, move |(), cx| {
        cx.dispatch_action(id, &CloseTapbacks);
        cx.dispatch_action(id, action.as_ref());
    });
}

impl Render for MessagePopup {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focused != Some(self.page) {
            window.focus(self.home());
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
            .on_action(cx.listener(|this, _: &PopupUp, window, cx| this.step_row(false, window, cx)))
            .on_action(cx.listener(|this, _: &PopupDown, window, cx| this.step_row(true, window, cx)))
            .on_action(cx.listener(|this, _: &PopupLeft, window, cx| this.step_column(false, window, cx)))
            .on_action(cx.listener(|this, _: &PopupRight, window, cx| this.step_column(true, window, cx)))
            .on_action(cx.listener(|this, _: &PopupNext, window, cx| this.step_part(true, window, cx)))
            .on_action(cx.listener(|this, _: &PopupPrevious, window, cx| this.step_part(false, window, cx)))
            .on_action(cx.listener(|this, _: &PopupPick, window, cx| match this.hot {
                Some(hot) => this.pick(hot, window, cx),
                // The search field types a space, and its own Return picks.
                None => cx.propagate(),
            }))
            .child(content)
    }
}

/// The glyph of my reaction on that part of the message.
pub fn mine(message: &messages_core::Message, part: u32) -> Option<String> {
    message
        .tapbacks
        .iter()
        .find(|t| t.from_me && t.part == part)
        .map(|t| tapback_glyph(t.kind, t.emoji.as_deref()).to_owned())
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
