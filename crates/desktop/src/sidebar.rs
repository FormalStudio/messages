//! Search, the pinned strip, the conversation list and the connection footer. The list is nd's
//! virtual list (an `NSTableView` on macOS): rows are keyed by conversation and versioned by what
//! they show, so a message in one chat re-renders that chat's row and nothing else.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use messages_core::conversations::{conversation_chats, conversation_focus, conversation_typing, conversation_unread};
use messages_core::format::format_list_date;
use messages_core::search::{SearchContext, parse_search_query, resolve_search_query};
use messages_core::transport::{ConnectionStatus, TransportKind};
use messages_core::{Chat, FocusStatus, GroupEvent, Message, chat_title, given_name, handle_name};
use nd::prelude::*;
use nd::theme::{Ground, Theme};

use crate::actions::*;
use crate::bridge::{self, Bridge, Topic};
use crate::ui;

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(250);
/// Messages' sidebar row, measured: a 40 pt avatar 28 pt from the window's edge on an 80 pt
/// row, the unread dot centred 19 pt in, the text 6 pt after the avatar.
const AVATAR_ROW: f32 = 40.;
const ROW_HEIGHT: f32 = 80.;
/// A conversation in WinUI's list view and in libadwaita's navigation sidebar: a 40 px picture,
/// the name over one line of preview.
const LIST_ROW: f32 = 64.;
/// Messages' search field: 62 pt from the window's top, 36 tall.
const SEARCH_TOP: f32 = 62.;
/// How far down the toolbar's band and blur reach over the sidebar: under the search field.
pub const SIDEBAR_BAND: f32 = 106.;
/// Messages' pinned grid: three a row, 10 pt in from the list's sides, 10 pt apart.
const PINNED_COLUMNS: usize = 3;
const PINNED_INSET: f32 = 10.;
/// How far libadwaita's highlights stand from the list's sides.
const HIGHLIGHT_INSET: f32 = 6.;
const PINNED_GAP: f32 = 10.;
/// The pinned strip on WinUI and GNOME: four a row at the list's own avatar step, as Phone Link
/// heads its conversations with the pinned people.
const PINNED_LIST_COLUMNS: usize = 4;
const PINNED_LIST_PICTURE: f32 = 48.;
/// The sidebar's width before the list has laid out once.
const SIDEBAR_DEFAULT: f32 = 320.;
/// Long enough that two lines of a row clip it, short enough to keep a novel out of the label.
const PREVIEW_CHARS: usize = 300;
const SEARCH_FAILED: &str = "Search failed. Try again.";
const OPERATOR_TIPS: [&str; 4] = [
    "from:name or from:me",
    "has:photo, has:video, has:file or has:link",
    "before:2024-01-01, after:2024-01-01",
    "in:chat name",
];

/// One row of the list.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Item {
    /// The pinned conversations' grid, the list's first row so it scrolls away with the list.
    Pinned,
    Chat(String),
    ResultsHeader,
    /// A search hit, by message guid.
    Result(String),
    Note,
}

pub struct Sidebar {
    list: ListState<Item>,
    page: bool,
    pinned: Vec<Arc<Chat>>,
    query: SharedString,
    results: Vec<Message>,
    search_error: Option<String>,
    search_epoch: u64,
    searching: bool,
    /// What the note row says when the list shows one.
    note: Option<(SharedString, Option<SharedString>)>,
    selected: Option<String>,
    pending_selection: Option<(String, u64)>,
}

/// The sidebar's line for a chat's last message.
pub fn preview_text(message: Option<&Message>, chat: &Chat) -> String {
    let Some(message) = message else {
        return if chat.is_group { "New group".to_owned() } else { "New conversation".to_owned() };
    };
    let who = if message.from_me {
        "You".to_owned()
    } else if let Some(sender) = &message.sender {
        given_name(sender)
    } else {
        String::new()
    };
    if message.date_retracted.is_some() {
        return format!("{who} unsent a message");
    }
    if let Some(event) = &message.group_event {
        return match event {
            GroupEvent::Rename { title } => format!("{who} named the conversation \u{201c}{title}\u{201d}"),
            GroupEvent::Join { who: joined } => {
                format!("{who} added {}", joined.as_ref().map(|h| handle_name(h)).unwrap_or("someone"))
            }
            GroupEvent::Remove { who: removed } => {
                format!("{who} removed {}", removed.as_ref().map(|h| handle_name(h)).unwrap_or("someone"))
            }
            GroupEvent::Leave => format!("{who} left the conversation"),
            GroupEvent::Photo => format!("{who} changed the group photo"),
            GroupEvent::Other => format!("{who} changed the conversation"),
        };
    }
    let mut body = message.text.split_whitespace().collect::<Vec<_>>().join(" ");
    if body.is_empty()
        && let Some(first) = message.attachments.first()
    {
        body = if message.is_audio {
            "Audio message".to_owned()
        } else if first.mime.starts_with("image/") {
            "Photo".to_owned()
        } else if first.mime.starts_with("video/") {
            "Video".to_owned()
        } else {
            first.name.clone()
        };
    }
    if message.attachment_pending {
        body = "Attachment".to_owned();
    }
    if chat.is_group && !message.from_me && !who.is_empty() {
        return format!("{who}: {body}");
    }
    body
}

/// A conversation's context menu, shared by its row, its pinned cell and the header.
pub fn chat_menu(menu: ContextMenu, chat: &Chat, open: bool, cx: &App) -> ContextMenu {
    let guid = chat.guid.clone();
    let menu = if open { menu.item("Open Conversation", OpenChat(guid.clone())).separator() } else { menu };
    let menu = menu
        .item(if chat.pinned { "Unpin" } else { "Pin" }, TogglePin(guid.clone()))
        .item(if chat.muted { "Show Alerts" } else { "Hide Alerts" }, ToggleMute(guid.clone()))
        .item(
            if chat.read_receipts == Some(false) { "Send Read Receipts" } else { "Read Without Receipts" },
            ToggleReceipts(guid.clone()),
        );
    let menu = if chat.unread {
        menu.item("Mark as Read", MarkChatRead(guid.clone()))
    } else {
        menu.item("Mark as Unread", MarkChatUnread(guid.clone()))
    };
    let menu = menu
        .item("Show Details", ShowDetails(guid.clone()))
        .item("Export Conversation\u{2026}", ExportChat(guid.clone()));
    if bridge::store(cx).is_some_and(|store| store.state().capabilities.delete_chat) {
        menu.separator().item_destructive("Delete Conversation", DeleteChat(guid))
    } else {
        menu
    }
}

/// The version a chat row renders at: anything it shows that can change.
fn row_version(chat: &Arc<Chat>, typing: bool, unread: bool, silenced: bool, contacts: usize, selected: bool) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (Arc::as_ptr(chat) as usize, typing, unread, silenced, contacts, selected).hash(&mut hasher);
    hasher.finish()
}

impl Sidebar {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        for topic in [Topic::ChatList, Topic::Selection, Topic::Connection, Topic::Contacts, Topic::Focus] {
            Bridge::watch(cx, topic, &weak);
        }
        Self {
            list: ListState::new(cx).estimated_row_height(px(64.)),
            page: false,
            pinned: Vec::new(),
            query: SharedString::default(),
            results: Vec::new(),
            search_error: None,
            search_epoch: 0,
            searching: false,
            note: None,
            selected: None,
            pending_selection: None,
        }
    }

    pub fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        ui::focus_id(window, cx, "sidebar-search");
    }

    fn set_query(&mut self, query: SharedString, cx: &mut Context<Self>) {
        if self.query == query {
            return;
        }
        self.query = query;
        if ui::look(cx) == ui::Look::Adwaita {
            self.results.clear();
            self.search_error = None;
            let parsed = parse_search_query(self.query.trim());
            self.searching = searches_messages(&parsed);
            // The toolbar owns the field, including the text it clears when leaving search.
            crate::root::with_root(cx, |_, cx| cx.notify());
        }
        self.search_epoch += 1;
        let epoch = self.search_epoch;
        let weak = cx.weak_entity();
        crate::rt::after(SEARCH_DEBOUNCE, move |cx| {
            weak.update(cx, |this, cx| {
                if this.search_epoch == epoch {
                    this.run_search(epoch, cx);
                }
            });
        });
        cx.notify();
    }

    fn run_search(&mut self, epoch: u64, cx: &mut Context<Self>) {
        let Some(store) = bridge::store(cx) else { return };
        let query = self.query.trim().to_owned();
        let parsed = parse_search_query(&query);
        if !searches_messages(&parsed) {
            if !self.results.is_empty() || self.search_error.is_some() {
                self.results.clear();
                self.search_error = None;
                cx.notify();
            }
            return;
        }
        let (text, mut filters) = {
            let state = store.state();
            resolve_search_query(&parsed, &SearchContext { contacts: &state.contacts, chats: &state.chats })
        };
        filters.limit = Some(20);
        let search = store.clone();
        crate::rt::spawn_for(
            cx.weak_entity(),
            async move { search.search_messages(&text, &filters).await },
            move |this, outcome, cx| {
                if this.search_epoch != epoch {
                    return;
                }
                this.searching = false;
                match outcome {
                    Ok(messages) => {
                        this.results = messages;
                        this.search_error = None;
                    }
                    Err(_) => {
                        this.results.clear();
                        this.search_error = Some(SEARCH_FAILED.to_owned());
                    }
                }
                cx.notify();
            },
        );
    }

    /// Whether the list is the whole page of a narrow window rather than the sidebar's.
    pub fn set_page(&mut self, page: bool, cx: &mut Context<Self>) {
        if self.page != page {
            self.page = page;
            cx.notify();
        }
    }

    /// The colours of the ground the list sits on.
    fn theme(&self, cx: &App) -> Theme {
        cx.theme().on(if self.page { Ground::Window } else { Ground::Sidebar })
    }

    /// A row with the hover fill nd's inset lists draw in a sidebar. Outside one nd clips an inset
    /// row's content short of its fill, and the pinned tiles with it, so there the rows draw it.
    fn page_row(&self, row: Div, height: Option<f32>, selected: bool, cx: &App) -> AnyElement {
        if !self.page {
            return row.into_any_element();
        }
        let theme = cx.theme();
        let fill = theme.hover(theme.surface.base);
        div()
            .when_some(height, |outer, height| outer.h(px(height)))
            .px(px(HIGHLIGHT_INSET))
            .py(px(1.))
            .child(
                row.when(height.is_some(), |row| row.h_full())
                    .px(px(12. - HIGHLIGHT_INSET))
                    .rounded(theme.radius.md)
                    .when(selected, |row| row.bg(fill))
                    .when(!selected, |row| row.hover(|style| style.bg(fill.opacity(0.5)))),
            )
            .into_any_element()
    }

    /// The search field, for the window's title bar (WinUI's AutoSuggestBox) or header bar
    /// (libadwaita's search toggle and bar); on macOS the sidebar floats its own.
    pub fn search_field(this: &Entity<Self>, cx: &App) -> TextField {
        let query = this.read(cx).query.clone();
        let (change, submit) = (this.clone(), this.clone());
        text_field("sidebar-search")
            .search()
            .text(query)
            .placeholder("Search")
            .label("Search")
            .on_change(move |e: &TextChanged, _, cx| change.update(cx, |this, cx| this.set_query(e.text.clone(), cx)))
            .on_submit(move |_: &TextSubmitted, window, cx| {
                let first = submit.read(cx).first_chat();
                if let Some(guid) = first {
                    Self::open(&guid, window, cx);
                }
            })
    }

    fn first_chat(&self) -> Option<String> {
        self.list.items().into_iter().find_map(|item| match item {
            Item::Chat(guid) => Some(guid),
            _ => None,
        })
    }

    fn open(guid: &str, window: &mut Window, cx: &mut App) {
        crate::ui::dispatch(window, cx, OpenChat(guid.to_owned()));
    }

    fn row(&mut self, item: Item, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match item {
            Item::Pinned => {
                let pinned = self.pinned.clone();
                self.pinned_strip(&pinned, cx)
            }
            Item::Chat(guid) => {
                let selected = self.selected.as_deref() == Some(guid.as_str());
                match ui::look(cx) {
                    ui::Look::Mac => chat_row(&guid, selected, &self.theme(cx), cx),
                    ui::Look::Fluent | ui::Look::Adwaita => match list_row(&guid, selected, &self.theme(cx), cx) {
                        Some(row) => self.page_row(row, Some(LIST_ROW), selected, cx),
                        None => div().into_any_element(),
                    },
                }
            }
            Item::ResultsHeader => {
                label("Messages").text_style(TextStyle::Caption1).secondary().ml_3().mt_3().into_any_element()
            }
            Item::Result(message) => self.result_row(&message, cx),
            Item::Note => {
                let (title, body) = self.note.clone().unwrap_or_default();
                v_flex()
                    .items_center()
                    .gap_1()
                    .pt_8()
                    .px_4()
                    .child(label(title).text_style(TextStyle::Headline))
                    .children(body.map(|body| label(body).secondary().wraps()))
                    .into_any_element()
            }
        }
    }

    fn result_row(&self, message_guid: &str, cx: &mut Context<Self>) -> AnyElement {
        let Some(message) = self.results.iter().find(|m| m.guid == message_guid).cloned() else {
            return div().into_any_element();
        };
        let Some(store) = bridge::store(cx) else { return div().into_any_element() };
        let chat = {
            let state = store.state();
            let guid = messages_core::conversations::conversation_guid(&state.grouping, &message.chat_guid).to_owned();
            state.chat(&guid).cloned()
        };
        let Some(chat) = chat else { return div().into_any_element() };
        let theme = self.theme(cx);
        let (chat_guid, target) = (chat.guid.clone(), message.guid.clone());
        let row = v_flex()
            .id(format!("result-{message_guid}"))
            .gap_0p5()
            .px_3()
            .py_2()
            .on_tap(move |_, window, cx| {
                Self::open(&chat_guid, window, cx);
                crate::thread::request_jump(&chat_guid, &target, cx);
            })
            .child(
                h_flex()
                    .gap_1()
                    .child(text(chat_title(&chat)).font_weight(FontWeight::SEMIBOLD).flex_1().min_w_0())
                    .child(
                        text(format_list_date(message.date, ui::now_ms()))
                            .text_size(theme.type_scale.caption)
                            .text_color(theme.text.secondary),
                    ),
            )
            .child(
                label(ui::clamp_preview(&preview_text(Some(&message), &chat), PREVIEW_CHARS))
                    .lines(2)
                    .text_size(theme.type_scale.caption)
                    .text_color(theme.text.secondary),
            );
        self.page_row(row, None, false, cx)
    }

    fn pinned_strip(&self, pinned: &[Arc<Chat>], cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme(cx);
        let store = bridge::store(cx);
        let look = ui::look(cx);
        let width = self.list.handle().0.borrow().width().unwrap_or(f64::from(SIDEBAR_DEFAULT)) as f32;
        // Messages keeps three pinned conversations a row and grows them with the sidebar: the
        // tiles share the row 10 pt in from each side, the picture 0.56 of a tile plus 17 pt
        // (73 pt at the 320 pt default, measured). WinUI and GNOME keep four a row at a fixed
        // size, inset and rounded as the list's own selection is so a tile's fill lines up with
        // a row's.
        let single = look == ui::Look::Adwaita && pinned.len() == 1;
        let (columns, inset, gap) = match look {
            ui::Look::Mac => (PINNED_COLUMNS, PINNED_INSET, PINNED_GAP),
            ui::Look::Fluent => (PINNED_LIST_COLUMNS, 4., 4.),
            ui::Look::Adwaita if single => (1, HIGHLIGHT_INSET, 0.),
            ui::Look::Adwaita => (PINNED_LIST_COLUMNS, HIGHLIGHT_INSET, 4.),
        };
        let picture = if look == ui::Look::Mac {
            let tile = ((width - 2. * inset) / columns as f32).max(60.);
            (tile * 0.56 + 17.).round()
        } else if single {
            AVATAR_ROW
        } else {
            PINNED_LIST_PICTURE
        };
        let list_selection = theme.hover(theme.surface.sidebar);
        let native = cx.backend().retains_frames();
        let fill = if look == ui::Look::Mac { theme.accent_fill } else { list_selection };
        let radius = if look == ui::Look::Mac { px(12.) } else { theme.radius.md };
        let cell = |chat: &Arc<Chat>| {
            let unread = store.as_ref().is_some_and(|s| conversation_unread(&s.state(), &chat.guid));
            let selected = self.selected.as_deref() == Some(chat.guid.as_str());
            let name = match chat.participants.first() {
                Some(person) if !single && !chat.is_group && chat.display_name.is_none() => given_name(person),
                _ => chat_title(chat),
            };
            let guid = chat.guid.clone();
            let menu_chat = chat.clone();
            let name_color = match look {
                ui::Look::Mac if selected && native => theme.text.on_accent,
                ui::Look::Mac => theme.text.secondary,
                _ => theme.text.primary,
            };
            v_flex()
                .id(format!("pinned-{}", chat.guid))
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_1()
                .py_2()
                .px_1()
                .when(single, |cell| cell.flex_row().px_3().gap_3())
                .relative()
                .rounded(radius)
                .when(look == ui::Look::Adwaita && !selected, |cell| cell.hover(|style| style.bg(list_selection)))
                .when(selected && native, |cell| cell.bg(fill))
                .when(selected && !native, |cell| {
                    cell.child(
                        list_selection_target()
                            .bg(fill)
                            .rounded(radius)
                            .when(look == ui::Look::Mac, |tile| tile.text_color(theme.text.on_accent))
                            .when(single, |tile| tile.text_color(theme.text.primary)),
                    )
                })
                .on_tap(move |_, window, cx| Self::open(&guid, window, cx))
                .context_menu(move |menu, _, cx| chat_menu(menu, &menu_chat, true, cx))
                .child(div().relative().child(ui::chat_avatar(chat, picture)).when(unread, |cell| {
                    cell.child(
                        ui::dot(theme.accent, if look == ui::Look::Mac { 14. } else { 12. })
                            .absolute()
                            .top(px(if look == ui::Look::Mac { 2. } else { 0. }))
                            .right(px(if look == ui::Look::Mac { 2. } else { 0. }))
                            .border_2()
                            .border_color(if selected && look != ui::Look::Mac {
                                list_selection
                            } else {
                                theme.surface.sidebar
                            }),
                    )
                }))
                .child(if single {
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(label(name).id(format!("pinned-{}.title", chat.guid)).font_weight(FontWeight::BOLD))
                        .child(label("Pinned").secondary().text_size(theme.type_scale.footnote))
                        .into_any_element()
                } else {
                    label(name)
                        .id(format!("pinned-{}.title", chat.guid))
                        .text_size(theme.type_scale.caption)
                        .when(unread && look != ui::Look::Mac, |name| name.font_weight(FontWeight::BOLD))
                        .max_w_full()
                        .text_color(name_color)
                        .into_any_element()
                })
                .into_any_element()
        };
        let rows = pinned.chunks(columns).map(|chunk| {
            let fillers = (chunk.len()..columns).map(|_| div().flex_1().into_any_element());
            h_flex().gap(px(gap)).children(chunk.iter().map(cell)).children(fillers)
        });
        v_flex()
            .id("pinned")
            .px(px(inset))
            .pb_2()
            .when(look != ui::Look::Mac, |strip| strip.pt_1())
            .gap(px(gap))
            .children(rows)
            .into_any_element()
    }

    /// The connection line. GNOME apps keep settings in the primary menu and speak up about the
    /// connection only when it needs attention, so there it shows only then.
    fn footer(&self, look: ui::Look, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = self.theme(cx);
        let (status, error, host, pending) = match bridge::store(cx) {
            Some(store) => {
                let state = store.state();
                let host = match &state.server {
                    Some(_) if store.transport().kind() == TransportKind::Demo => "Demo data".to_owned(),
                    Some(server) => {
                        format!("macOS {}", server.macos_version.clone().unwrap_or_default()).trim().to_owned()
                    }
                    None => String::new(),
                };
                (state.status, state.connection_error.clone(), host, store.pending_sends())
            }
            None => (ConnectionStatus::Connecting, None, String::new(), 0),
        };
        let queued = if pending > 0 {
            format!(
                " \u{b7} {}",
                messages_core::format::pluralize(pending, "message waiting", Some("messages waiting"))
            )
        } else {
            String::new()
        };
        let healthy = status == ConnectionStatus::Online && error.is_none() && pending == 0;
        if look == ui::Look::Adwaita && healthy {
            return None;
        }
        let (color, text_label) = match status {
            ConnectionStatus::Online => match error {
                Some(error) => (theme.warning, format!("{error}{queued}")),
                None => (theme.success, format!("{host}{queued}")),
            },
            ConnectionStatus::Connecting => (theme.warning, format!("Connecting\u{2026}{queued}")),
            ConnectionStatus::Offline => (theme.danger, format!("Offline, retrying\u{2026}{queued}")),
        };
        h_flex()
            .id("sidebar-footer")
            .gap_2()
            .h(px(38.))
            .pl_3()
            .pr_2()
            .flex_none()
            .child(ui::dot(color, 8.))
            .child(
                text(text_label)
                    .id("connection-status")
                    .text_size(theme.type_scale.caption)
                    .text_color(theme.text.secondary)
                    .flex_1()
                    .min_w_0(),
            )
            .when(look != ui::Look::Adwaita, |row| {
                row.child(
                    icon_button("settings", Icon::Settings)
                        .tooltip(format!("Settings ({})", ui::shortcut(",", false)))
                        .on_click(|_, window, cx| crate::ui::dispatch(window, cx, OpenSettings)),
                )
            })
            .into_any_element()
            .into()
    }
}

fn searches_messages(parsed: &messages_core::search::ParsedSearchQuery) -> bool {
    parsed.text.trim().len() >= 2 || has_filter(parsed)
}

fn has_filter(parsed: &messages_core::search::ParsedSearchQuery) -> bool {
    parsed.from_me
        || !parsed.senders.is_empty()
        || parsed.attachments.is_some()
        || parsed.links
        || parsed.before.is_some()
        || parsed.after.is_some()
        || !parsed.chat_names.is_empty()
}

/// One conversation in Messages' list on macOS: unread dot, avatar, title with the muted bell and Focus moon,
/// date, and two lines of preview (or "Typing…" in the accent).
fn chat_row(guid: &str, selected: bool, theme: &Theme, cx: &mut App) -> AnyElement {
    let Some(store) = bridge::store(cx) else { return div().into_any_element() };
    let (chat, unread, typing, silenced) = {
        let state = store.state();
        let Some(chat) = state.chat(guid).cloned() else { return div().into_any_element() };
        (
            chat,
            conversation_unread(&state, guid),
            conversation_typing(&state, guid),
            conversation_focus(&state, guid) == FocusStatus::Silenced,
        )
    };
    let preview = if typing {
        "Typing\u{2026}".to_owned()
    } else {
        ui::clamp_preview(&preview_text(chat.last_message.as_ref(), &chat), PREVIEW_CHARS)
    };
    let date = if chat.last_activity > 0 { format_list_date(chat.last_activity, ui::now_ms()) } else { String::new() };
    let menu_chat = chat.clone();
    // The table's selection highlight sits under a selected row; secondary text loses its
    // contrast there, so the row's own lines take the primary colour.
    let secondary = if selected { theme.text.primary } else { theme.text.secondary };
    h_flex()
        .id(format!("chat-{}", chat.identifier))
        .h(px(ROW_HEIGHT))
        .pr_3()
        .context_menu(move |menu, _, cx| chat_menu(menu, &menu_chat, false, cx))
        .child(
            // The source list insets the row 16 pt; the dot's centre lands 19 pt from the edge
            // and the avatar 28, as measured in Messages.
            div().w(px(12.)).flex().flex_none().when(unread, |col| {
                col.child(ui::dot(theme.accent, 8.).ml(px(-1.)).id(format!("unread-{}", chat.identifier)))
            }),
        )
        .child(ui::chat_avatar(&chat, AVATAR_ROW))
        .child(
            v_flex()
                .ml(px(6.))
                .flex_1()
                .min_w_0()
                .h_full()
                .justify_center()
                .gap_0p5()
                .relative()
                // The hairline under each row, from the text's edge, as Messages draws them.
                .when(!selected, |col| col.child(separator().absolute().bottom_0().left_0().right_0()))
                .child(
                    h_flex()
                        .gap_1()
                        // One line, cut with an ellipsis, as Messages' names are.
                        .child(label(chat_title(&chat)).font_weight(FontWeight::BOLD).flex_1().min_w_0())
                        .when(silenced, |row| row.child(icon(Icon::Moon, 11.).text_color(secondary).label("Focus on")))
                        .when(chat.muted, |row| {
                            row.child(icon(Icon::BellOff, 11.).text_color(secondary).label("Alerts hidden"))
                        })
                        .child(label(date).text_size(theme.type_scale.footnote).text_color(secondary).flex_none()),
                )
                .child(
                    label(preview).lines(2).text_size(theme.type_scale.footnote).text_color(if typing && !selected {
                        theme.accent
                    } else {
                        secondary
                    }),
                ),
        )
        .into_any_element()
}

/// One conversation as WinUI's list view and libadwaita's navigation sidebar show it: the picture,
/// the name (bold while unread) with the date, one line of preview and the unread dot after it.
fn list_row(guid: &str, selected: bool, theme: &Theme, cx: &mut App) -> Option<Div> {
    let store = bridge::store(cx)?;
    let (chat, unread, typing, silenced) = {
        let state = store.state();
        let chat = state.chat(guid).cloned()?;
        (
            chat,
            conversation_unread(&state, guid),
            conversation_typing(&state, guid),
            conversation_focus(&state, guid) == FocusStatus::Silenced,
        )
    };
    let preview = if typing {
        "Typing\u{2026}".to_owned()
    } else {
        ui::clamp_preview(&preview_text(chat.last_message.as_ref(), &chat), PREVIEW_CHARS)
    };
    let date = if chat.last_activity > 0 { format_list_date(chat.last_activity, ui::now_ms()) } else { String::new() };
    let menu_chat = chat.clone();
    // The selected row's fill takes secondary text under 4.5:1, as in chat_row.
    let secondary = if selected { theme.text.primary } else { theme.text.secondary };
    let row = h_flex()
        .id(format!("chat-{}", chat.identifier))
        .h(px(LIST_ROW))
        // Clear of the list's selection inset (4 on WinUI, 6 on libadwaita) by the row's padding.
        .px(px(12.))
        .gap(px(12.))
        .context_menu(move |menu, _, cx| chat_menu(menu, &menu_chat, false, cx))
        .child(ui::chat_avatar(&chat, AVATAR_ROW))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(
                            label(chat_title(&chat))
                                .font_weight(if unread { FontWeight::BOLD } else { FontWeight::NORMAL })
                                .flex_1()
                                .min_w_0(),
                        )
                        .when(silenced, |row| row.child(icon(Icon::Moon, 11.).text_color(secondary).label("Focus on")))
                        .when(chat.muted, |row| {
                            row.child(icon(Icon::BellOff, 11.).text_color(secondary).label("Alerts hidden"))
                        })
                        .child(label(date).text_size(theme.type_scale.caption).text_color(secondary).flex_none()),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            label(preview)
                                .when(theme.preset == nd::theme::Preset::Fluent, |label| label.lines(1))
                                .text_size(theme.type_scale.footnote)
                                .text_color(if typing && !selected { theme.accent } else { secondary })
                                .flex_1()
                                .min_w_0(),
                        )
                        .when(unread, |row| {
                            row.child(ui::dot(theme.accent, 8.).id(format!("unread-{}", chat.identifier)))
                        }),
                ),
        );
    Some(row)
}

impl Render for Sidebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = bridge::store(cx);
        let query = self.query.trim().to_owned();
        let has_query = !query.is_empty();
        let parsed = parse_search_query(&query);
        let free_text = parsed.text.trim().to_lowercase();

        let (people, status, empty, selected, contacts) = match &store {
            Some(store) => {
                let state = store.state();
                (
                    conversation_chats(&state),
                    state.status,
                    state.chats.is_empty(),
                    state.selected_chat.clone(),
                    Arc::as_ptr(&state.contacts) as usize,
                )
            }
            None => (Vec::new(), ConnectionStatus::Connecting, true, None, 0),
        };
        let selected = match &self.pending_selection {
            Some((guid, revision)) if *revision == Bridge::selection_revision(cx) => Some(guid.clone()),
            _ => {
                self.pending_selection = None;
                selected
            }
        };
        if !people.is_empty() {
            crate::trace::once(&crate::trace::FIRST_ROWS, "conversation rows render");
        }
        for chat in &people {
            {
                let weak = cx.weak_entity();
                Bridge::watch(cx, Topic::Chat(chat.guid.clone()), &weak);
            }
            {
                let weak = cx.weak_entity();
                Bridge::watch(cx, Topic::Typing(chat.guid.clone()), &weak);
            }
        }
        let visible: Vec<Arc<Chat>> = if free_text.is_empty() {
            people
        } else {
            people
                .into_iter()
                .filter(|chat| {
                    let mut haystack = format!("{} {}", chat_title(chat), chat.identifier);
                    for participant in &chat.participants {
                        haystack.push(' ');
                        haystack.push_str(&participant.address);
                        if let Some(name) = &participant.name {
                            haystack.push(' ');
                            haystack.push_str(name);
                        }
                    }
                    haystack.to_lowercase().contains(&free_text)
                })
                .collect()
        };
        let pinned: Vec<Arc<Chat>> =
            if has_query { Vec::new() } else { visible.iter().filter(|chat| chat.pinned).cloned().collect() };
        let rest: Vec<Arc<Chat>> =
            if has_query { visible } else { visible.into_iter().filter(|chat| !chat.pinned).collect() };

        let look = ui::look(cx);
        let mut rows: Vec<(Item, u64)> = Vec::with_capacity(rest.len() + 4);
        if let Some(store) = &store
            && !pinned.is_empty()
        {
            let state = store.state();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for chat in &pinned {
                row_version(
                    chat,
                    conversation_typing(&state, &chat.guid),
                    conversation_unread(&state, &chat.guid),
                    conversation_focus(&state, &chat.guid) == FocusStatus::Silenced,
                    contacts,
                    selected.as_deref() == Some(chat.guid.as_str()),
                )
                .hash(&mut hasher);
            }
            // The grid's pictures follow the list's width.
            (self.list.handle().0.borrow().width().unwrap_or(0.) as i64).hash(&mut hasher);
            rows.push((Item::Pinned, hasher.finish()));
        }
        self.pinned = pinned;
        if let Some(store) = &store {
            let state = store.state();
            let version = |chat: &Arc<Chat>| {
                row_version(
                    chat,
                    conversation_typing(&state, &chat.guid),
                    conversation_unread(&state, &chat.guid),
                    conversation_focus(&state, &chat.guid) == FocusStatus::Silenced,
                    contacts,
                    selected.as_deref() == Some(chat.guid.as_str()),
                )
            };
            rows.extend(rest.iter().map(|chat| (Item::Chat(chat.guid.clone()), version(chat))));
        }
        if has_query && !self.results.is_empty() {
            rows.push((Item::ResultsHeader, 0));
            let mut seen = HashMap::new();
            for (i, message) in self.results.iter().enumerate() {
                if seen.insert(message.guid.clone(), i).is_none() {
                    rows.push((Item::Result(message.guid.clone()), self.search_epoch));
                }
            }
        }
        self.note = if self.searching && rest.is_empty() {
            Some(("Searching…".into(), None))
        } else if has_query && rest.is_empty() && self.results.is_empty() {
            Some(match &self.search_error {
                Some(error) => (error.clone().into(), None),
                None if look == ui::Look::Adwaita => {
                    ("No Results".into(), Some("Try a different name, number or message.".into()))
                }
                None => (
                    format!("No Results for \u{201c}{query}\u{201d}").into(),
                    Some("Try a name, number or a word from a message.".into()),
                ),
            })
        } else if !has_query && empty && status == ConnectionStatus::Online {
            Some(("No Conversations Yet".into(), Some("Start one with the compose button.".into())))
        } else {
            None
        };
        if let Some((title, _)) = &self.note {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            title.hash(&mut hasher);
            rows.push((Item::Note, hasher.finish()));
        }
        for (_, version) in &mut rows {
            *version ^= u64::from(self.page);
        }
        self.list.set_items_versioned(rows, cx);
        self.selected = selected;
        let active = self.selected.as_ref().map(|guid| {
            if !cx.backend().retains_frames() && self.pinned.iter().any(|chat| chat.guid == *guid) {
                Item::Pinned
            } else {
                Item::Chat(guid.clone())
            }
        });

        let theme = self.theme(cx);
        let show_tips = look != ui::Look::Adwaita
            && has_query
            && !has_filter(&parsed)
            && rest.is_empty()
            && self.pinned.is_empty()
            && self.results.is_empty()
            && query.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
        let tips = show_tips.then(|| {
            v_flex()
                .gap_0p5()
                .px_3()
                .pb_2()
                .child(label("Search Tips").text_style(TextStyle::Caption1).secondary())
                .children(
                    OPERATOR_TIPS
                        .iter()
                        .map(|tip| text(*tip).text_size(theme.type_scale.caption).text_color(theme.text.secondary)),
                )
        });
        // On macOS the list runs up under the toolbar and the search field, which float over its
        // top as in Messages: rows scroll under them into the toolbar's blur. Elsewhere the field
        // lives in the window's title or header bar and the list starts under it.
        let (search_float, tips_head, tips_float) = if look == ui::Look::Mac {
            let search = div().px_2().child(
                text_field("sidebar-search")
                    .search()
                    .large()
                    .text(self.query.clone())
                    .placeholder("Search")
                    .label("Search")
                    .on_change(cx.listener(|this, e: &TextChanged, _, cx| this.set_query(e.text.clone(), cx)))
                    .on_submit(cx.listener(|this, _: &TextSubmitted, window, cx| {
                        if let Some(guid) = this.first_chat() {
                            Self::open(&guid, window, cx);
                        }
                    })),
            );
            (
                Some(search.absolute().top(px(SEARCH_TOP)).left_0().right_0()),
                None,
                tips.map(|tips| div().absolute().top(px(SIDEBAR_BAND)).left_0().right_0().child(tips)),
            )
        } else {
            (None, tips.map(|tips| tips.pt_2()), None)
        };
        // WinUI's list pane opens with its title and the compose button, as Phone Link and Teams
        // head their conversation lists.
        let fluent_head = (look == ui::Look::Fluent).then(|| {
            h_flex()
                .id("sidebar-head")
                .h(px(48.))
                .pl(px(16.))
                .pr(px(8.))
                .flex_none()
                .items_center()
                .child(label("Chats").text_style(TextStyle::Title3).flex_1())
                .child(
                    icon_button("new-chat", Icon::SquarePen)
                        .tooltip("New Message")
                        .on_click(|_, window, cx| crate::ui::dispatch(window, cx, NewChat)),
                )
        });
        v_flex()
            .id("sidebar")
            .size_full()
            .relative()
            .context_menu(|menu, _, _| menu.item("New Message", NewChat))
            .children(fluent_head)
            .children(tips_head)
            .child(
                list("chats", &self.list, cx.processor(Self::row))
                    .map(|list| if self.page { list.own_highlight() } else { list.inset() })
                    .estimated_row_height(px(if look == ui::Look::Mac { ROW_HEIGHT } else { LIST_ROW }))
                    .selected_opt(active)
                    // Only the individual tiles can open a pinned chat.
                    .selectable(|item, _| !matches!(item, Item::Pinned | Item::ResultsHeader | Item::Note))
                    .on_select(cx.listener(|this, e: &SelectEvent<Item>, window, cx| match &e.key {
                        Item::Chat(guid) => {
                            this.pending_selection = Some((guid.clone(), Bridge::selection_revision(cx)));
                            cx.notify();
                            Self::open(guid, window, cx);
                        }
                        Item::Pinned | Item::Result(_) | Item::ResultsHeader | Item::Note => {}
                    }))
                    .flex_1()
                    .min_h_0(),
            )
            .children(self.footer(look, cx))
            .children(search_float)
            .children(tips_float)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_keeps_the_clicked_row_until_the_store_selects_it() {
        use nd::theme::{Preset, ThemeRegistry, ThemeState};
        use nd::virtual_list::RowsSelected;

        let mut app = nd::test::TestApp::new();
        app.set_global(ThemeState(ThemeRegistry::new(Preset::MacOs)));
        Bridge::install(&mut app);
        let config = messages_core::config::Config { demo: true, ..Default::default() };
        let runtime = crate::rt::handle();
        let store = crate::root::build_store(&config, runtime.clone(), None).unwrap();
        let alex = "iMessage;-;+14155550134";
        let family = "iMessage;+;chat240119384759";
        runtime.block_on(async {
            store.start().await;
            store.select_chat(Some(alex)).await;
        });
        app.set_global(bridge::StoreHandle(Some(store.clone())));
        let window = app.open_window(nd::test::Size { width: 320., height: 600. }, |window, cx| {
            cx.new(|cx| Sidebar::new(window, cx))
        });
        let root = app.semantic_window(window.id()).unwrap().root;
        let node = root.iter().find(|n| n.test_id.as_deref() == Some("chats")).unwrap().id;
        let list = window.root().read(&app).list.clone();
        let chat = |guid: &str| Item::Chat(guid.to_owned());
        assert_eq!(list.selected(), [chat(alex)]);
        app.emit(node, RowsSelected::new(vec![list.row_of(&chat(family)).unwrap()]));
        assert_eq!(list.selected(), [chat(family)]);
        Bridge::deliver(&mut app, Ok(messages_core::StoreEvent::ChatList));
        app.run_until_idle();
        assert_eq!(list.selected(), [chat(family)]);
        for guid in [family, alex] {
            runtime.block_on(store.select_chat(Some(guid)));
            Bridge::deliver(&mut app, Ok(messages_core::StoreEvent::Selection));
            app.run_until_idle();
            assert_eq!(list.selected(), [chat(guid)]);
        }
    }

    #[test]
    fn a_multi_line_message_previews_as_one_line() {
        let chat = Chat { guid: "c".into(), ..Chat::default() };
        let message = Message { text: "one\ntwo\n\nthree".into(), ..Message::default() };
        assert_eq!(preview_text(Some(&message), &chat), "one two three");
        assert_eq!(preview_text(None, &chat), "New conversation");
    }
}
