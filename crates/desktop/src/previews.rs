//! What a conversation has to preview: its pictures, animated ones included, and videos in the
//! order they were sent, each with where its content stands. A viewer keeps the current one by
//! its attachment's guid, as messages arrive, load and go while it is open.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use messages_core::{Attachment, DownloadProgress, Message};
use nd::components::media::ImageSource;

use crate::actions::{AttachmentRef, MessageRef};
use crate::message::Media;
use crate::ui;

/// How far the downloads under way are, by attachment guid.
pub type Downloads = HashMap<String, DownloadProgress>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewKind {
    Image,
    Video,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PreviewContent {
    /// On the server only; nothing fetches it.
    Remote,
    /// How much is here, from 0 to 1, where the server gave the size.
    Loading(Option<f32>),
    Failed(String),
    File(PathBuf),
    /// A picture that came as bytes and has no file.
    Bytes(ImageSource),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    pub kind: PreviewKind,
    /// What save, copy, open and download act on.
    pub reference: AttachmentRef,
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    /// In pixels, upright, when known.
    pub size: Option<(u32, u32)>,
    pub duration_ms: Option<f64>,
    /// A video's still.
    pub poster: Option<PathBuf>,
    pub content: PreviewContent,
}

impl Preview {
    fn of(message: &Message, attachment: &Attachment, media: &Media, downloads: &Downloads) -> Option<Self> {
        let kind = match attachment.mime.split('/').next() {
            _ if attachment.hidden => return None,
            Some("image") => PreviewKind::Image,
            Some("video") => PreviewKind::Video,
            _ => return None,
        };
        Some(Self {
            kind,
            reference: AttachmentRef {
                at: MessageRef { chat: message.chat_guid.clone(), message: message.guid.clone() },
                attachment: attachment.guid.clone(),
            },
            name: attachment.name.clone(),
            mime: attachment.mime.clone(),
            bytes: attachment.bytes,
            size: attachment.width.zip(attachment.height),
            duration_ms: attachment.duration_ms,
            // An empty path marks a poster still being made, or one that could not be.
            poster: media.posters.get(&attachment.guid).filter(|p| !p.as_os_str().is_empty()).cloned(),
            content: PreviewContent::of(attachment, media, downloads),
        })
    }

    pub fn guid(&self) -> &str {
        &self.reference.attachment
    }

    pub fn picture(&self) -> Option<ImageSource> {
        match &self.content {
            PreviewContent::File(path) if self.kind == PreviewKind::Image => Some(ImageSource::path(path)),
            PreviewContent::Bytes(source) => Some(source.clone()),
            _ => None,
        }
    }

    pub fn is_here(&self) -> bool {
        matches!(self.content, PreviewContent::File(_) | PreviewContent::Bytes(_))
    }
}

impl PreviewContent {
    fn of(attachment: &Attachment, media: &Media, downloads: &Downloads) -> Self {
        let guid = &attachment.guid;
        if let Some(path) = &attachment.local_path {
            // The error of a failed save or open is under the same guid and is not about this.
            return match path.to_str().filter(|p| p.starts_with("data:")) {
                None => Self::File(path.clone()),
                Some(url) => match ui::image_source(url) {
                    Some(source) => Self::Bytes(source),
                    None => Self::Failed("Could not read this item.".into()),
                },
            };
        }
        // A download has no progress before its first bytes and between its last and the path.
        if let Some(progress) = downloads.get(guid) {
            Self::Loading(progress.fraction())
        } else if media.fetching.contains(guid) {
            Self::Loading(None)
        } else if media.failed.contains(guid) {
            Self::Failed(media.errors.get(guid).cloned().unwrap_or_else(|| "Could not download.".into()))
        } else {
            Self::Remote
        }
    }
}

/// Everything `messages` has to preview, in their order.
pub fn previews(messages: &[Arc<Message>], media: &Media, downloads: &Downloads) -> Vec<Preview> {
    messages.iter().flat_map(|m| m.attachments.iter().filter_map(|a| Preview::of(m, a, media, downloads))).collect()
}

/// The item `delta` along from `current`, wrapping at the ends; the first when `current` is gone.
pub fn neighbour<'a>(items: &'a [Preview], current: &str, delta: isize) -> Option<&'a Preview> {
    match items.iter().position(|p| p.guid() == current) {
        Some(index) => items.get((index as isize + delta).rem_euclid(items.len() as isize) as usize),
        None => items.first(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(guid: &str, mime: &str, path: Option<&str>) -> Attachment {
        Attachment {
            guid: guid.into(),
            name: format!("{guid}.bin"),
            mime: mime.into(),
            bytes: 10,
            width: None,
            height: None,
            measured: false,
            is_sticker: false,
            local_path: path.map(PathBuf::from),
            hidden: false,
            duration_ms: None,
        }
    }

    fn message(guid: &str, attachments: Vec<Attachment>) -> Arc<Message> {
        Arc::new(Message { guid: guid.into(), chat_guid: "c".into(), attachments, ..Message::default() })
    }

    fn content(attachment: Attachment, media: &Media) -> PreviewContent {
        previews(&[message("m", vec![attachment])], media, &Downloads::new()).remove(0).content
    }

    #[test]
    fn pictures_and_videos_are_listed_in_order_and_nothing_else() {
        let hidden = Attachment { hidden: true, ..file("hidden", "image/png", None) };
        let messages = [
            message("1", vec![file("a", "image/jpeg", None), file("pdf", "application/pdf", None)]),
            message("2", vec![hidden, file("note", "audio/mp4", None)]),
            message("3", vec![file("b", "video/mp4", None), file("c", "image/gif", None)]),
        ];
        let items = previews(&messages, &Media::default(), &Downloads::new());
        assert_eq!(items.iter().map(Preview::guid).collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(items[1].kind, PreviewKind::Video);
        assert_eq!(items[2].reference.at, MessageRef { chat: "c".into(), message: "3".into() });
    }

    #[test]
    fn a_download_goes_from_remote_through_loading_to_the_file_or_its_error() {
        let absent = || file("a", "image/png", None);
        let mut media = Media::default();
        assert_eq!(content(absent(), &media), PreviewContent::Remote);
        media.failed.insert("a".into());
        assert_eq!(content(absent(), &media), PreviewContent::Failed("Could not download.".into()));
        media.errors.insert("a".into(), "offline".into());
        assert_eq!(content(absent(), &media), PreviewContent::Failed("offline".into()));
        media.fetching.insert("a".into());
        assert_eq!(content(absent(), &media), PreviewContent::Loading(None));
        assert_eq!(
            content(file("a", "image/png", Some("/cache/a.png")), &media),
            PreviewContent::File("/cache/a.png".into())
        );
    }

    #[test]
    fn a_download_under_way_says_how_much_is_here_when_the_size_is_known() {
        let messages = [message("m", vec![file("a", "image/png", None)])];
        let at = |received, total| {
            let downloads = Downloads::from([("a".into(), DownloadProgress { received, total })]);
            previews(&messages, &Media::default(), &downloads).remove(0)
        };
        assert_eq!(at(25, Some(100)).content, PreviewContent::Loading(Some(0.25)));
        assert_eq!(at(25, None).content, PreviewContent::Loading(None));
        assert!(!at(100, Some(100)).is_here());
        let again = Media { failed: ["a".into()].into(), ..Media::default() };
        let downloads = Downloads::from([("a".into(), DownloadProgress { received: 1, total: Some(2) })]);
        assert_eq!(previews(&messages, &again, &downloads)[0].content, PreviewContent::Loading(Some(0.5)));
    }

    #[test]
    fn a_picture_without_a_file_is_its_bytes() {
        let media = Media::default();
        let bytes = file("a", "image/png", Some("data:image/png;base64,aGk="));
        let items = previews(&[message("m", vec![bytes])], &media, &Downloads::new());
        assert!(matches!(items[0].content, PreviewContent::Bytes(_)));
        assert!(items[0].picture().is_some() && items[0].is_here());
        let broken = content(file("a", "image/png", Some("data:image/png;base64,?")), &media);
        assert!(matches!(broken, PreviewContent::Failed(_)));
    }

    #[test]
    fn a_video_has_its_poster_once_there_is_one() {
        let mut media = Media::default();
        let clip = [message("m", vec![file("v", "video/mp4", Some("/cache/v.mp4"))])];
        media.posters.insert("v".into(), PathBuf::new());
        assert_eq!(previews(&clip, &media, &Downloads::new())[0].poster, None);
        media.posters.insert("v".into(), "/cache/v.jpg".into());
        let item = &previews(&clip, &media, &Downloads::new())[0];
        assert_eq!(item.poster.as_deref(), Some(std::path::Path::new("/cache/v.jpg")));
        assert_eq!(item.picture(), None);
    }

    #[test]
    fn stepping_wraps_and_survives_the_current_one_going() {
        let all: Vec<_> = ["a", "b", "c"].map(|g| file(g, "image/png", None)).into();
        let items = previews(&[message("m", all)], &Media::default(), &Downloads::new());
        let at = |current: &str, delta| neighbour(&items, current, delta).map(Preview::guid);
        assert_eq!((at("a", -1), at("c", 1), at("a", 1)), (Some("c"), Some("a"), Some("b")));
        assert_eq!(at("gone", 1), Some("a"));
        assert_eq!(neighbour(&[], "a", 1), None);
    }
}
