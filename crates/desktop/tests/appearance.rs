//! Tier 2: the appearance audit over every window in light, dark and matugen, on both backend
//! kinds, on the demo conversations with a thread open. Fails on a colour that is not a theme
//! token and on text under WCAG contrast.

use std::sync::Arc;

use messages::message::{Media, RowProps};
use messages::rows::{BuildOptions, Row, build_rows};
use messages_core::{Attachment, Capabilities, Message, UrlPreview};
use nd::prelude::*;

/// The states of a slow, waiting or failed download, and a link's card: the demo's own files
/// arrive too soon for the audit to see them.
struct Downloads {
    rows: Vec<Row>,
    media: Media,
}

impl Downloads {
    fn new() -> Self {
        let file = |guid: &str, mime: &str| Attachment {
            guid: guid.into(),
            name: guid.into(),
            mime: mime.into(),
            bytes: 812_344,
            width: None,
            height: None,
            measured: false,
            is_sticker: false,
            local_path: None,
            hidden: false,
            duration_ms: None,
        };
        let sent = [
            vec![file("loading.jpg", "image/jpeg")],
            vec![file("waiting.jpg", "image/jpeg")],
            vec![file("failed.jpg", "image/jpeg")],
            vec![file("one.jpg", "image/jpeg"), file("two.jpg", "image/jpeg")],
            vec![file("waiting.pdf", "application/pdf")],
            vec![file("loading.pdf", "application/pdf")],
            vec![file("failed.pdf", "application/pdf")],
            vec![file("tile.pdf", "application/pdf")],
            vec![file("loading-tile.pdf", "application/pdf")],
            vec![file("failed-tile.pdf", "application/pdf")],
            vec![],
        ];
        let date = messages::ui::now_ms();
        let mut messages: Vec<Arc<Message>> = (0..)
            .zip(sent)
            .map(|(n, attachments)| Message {
                guid: format!("message-{n}"),
                date: date + n,
                attachment_pending: attachments.is_empty(),
                attachments,
                ..Message::default()
            })
            .map(Arc::new)
            .collect();
        let url = "https://example.com/article";
        messages.push(Arc::new(Message {
            guid: "link".into(),
            date: date + 100,
            text: url.into(),
            url_preview: Some(UrlPreview {
                url: url.into(),
                title: Some("An article".into()),
                site_name: Some("Example".into()),
                ..UrlPreview::default()
            }),
            ..Message::default()
        }));
        let options =
            BuildOptions { is_group: false, typing: false, loading: false, online: true, silenced_by: None, now: date };
        let media = Media {
            fetching: ["loading.jpg", "loading.pdf", "loading-tile.pdf"].map(String::from).into(),
            failed: ["failed.jpg", "failed-tile.pdf"].map(String::from).into(),
            errors: [("failed.pdf".to_owned(), "Could not download".to_owned())].into(),
            compact_attachments: ["message-7", "message-8", "message-9"].map(String::from).into(),
            ..Media::default()
        };
        Self { rows: build_rows(&messages, &options), media }
    }
}

impl Render for Downloads {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let props = RowProps {
            primary: "chat".into(),
            is_group: false,
            max_width: 300,
            capabilities: Capabilities::default(),
            assistant: false,
            quote: None,
            replies: None,
            highlighted: false,
            translation: None,
            hovered: false,
        };
        v_flex().size_full().children(self.rows.iter().filter_map(|row| match row {
            Row::Message(data) => Some(messages::message::render(data, &props, &self.media, &theme)),
            _ => None,
        }))
    }
}

fn main() {
    nd::audit::Audit::new("messages", messages::app)
        .window("main", |cx| messages::open_demo(cx).id())
        .window("selected-pin", |cx| {
            messages::open_demo_with(cx, messages::DEFAULT_SIZE, Some("iMessage;+;chat550193847261")).id()
        })
        .window("downloads", |cx| {
            messages::init(cx);
            let options = WindowOptions::main("downloads").size(size(px(500.), px(2400.)));
            cx.open_window(options, |_, cx| cx.new(|_| Downloads::new())).id()
        })
        .run()
}
