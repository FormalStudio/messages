//! What a conversation has to preview: its pictures, animated ones included, and videos in the
//! order they were sent, each with where its content stands. A viewer keeps the current one by
//! its attachment's guid, as messages arrive, load and go while it is open.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use messages_core::format::format_bytes;
use messages_core::{Attachment, DownloadProgress, Message};
use nd::components::media::ImageSource;
use nd::core::time::Duration;
use nd::preview::{Content, Data, Item};

use crate::actions::{AttachmentRef, MessageRef};
use crate::message::Media;
use crate::ui;

/// How far the downloads under way are, by attachment guid.
pub type Downloads = HashMap<String, DownloadProgress>;

#[derive(Clone, Debug, PartialEq)]
pub enum PreviewContent {
    /// On the server only; nothing fetches it.
    Remote,
    /// How much is here, from 0 to 1, where the server gave the size.
    Loading(Option<f32>),
    Failed(String),
    File(PathBuf),
    /// A picture that came inside its message and has no file.
    DataUrl(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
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
        shows(attachment).then(|| Self {
            reference: AttachmentRef {
                at: MessageRef { chat: message.chat_guid.clone(), message: message.guid.clone() },
                attachment: attachment.guid.clone(),
            },
            name: attachment.name.clone(),
            mime: attachment.mime.clone(),
            bytes: attachment.bytes,
            // The server says 0 by 0 for a size it does not know.
            size: attachment.width.zip(attachment.height).filter(|(w, h)| *w > 0 && *h > 0),
            duration_ms: attachment.duration_ms,
            // An empty path marks a poster still being made, or one that could not be.
            poster: media.posters.get(&attachment.guid).filter(|p| !p.as_os_str().is_empty()).cloned(),
            content: PreviewContent::of(attachment, media, downloads),
        })
    }

    pub fn guid(&self) -> &str {
        &self.reference.attachment
    }

    /// What nd's preview shows of it.
    pub fn item(&self) -> Item {
        let content = match &self.content {
            PreviewContent::Remote => Content::Absent,
            PreviewContent::Loading(part) => Content::Loading(*part),
            PreviewContent::Failed(why) => Content::Failed(why.clone().into()),
            PreviewContent::File(path) => Content::Ready(Data::Path(path.clone())),
            PreviewContent::DataUrl(url) => match ui::data_url(url) {
                Some((key, bytes)) => Content::Ready(Data::Bytes { key, bytes: bytes.into() }),
                None => Content::Failed("Could not read this item.".into()),
            },
        };
        let mut item = Item::new(self.guid().to_owned(), self.name.clone(), content)
            .mime(self.mime.clone())
            .facts([format_bytes(self.bytes)]);
        if let Some((width, height)) = self.size {
            item = item.pixels(width, height);
        }
        // The server's word: no number, or one past what a duration holds, is no length.
        let length = self.duration_ms.and_then(|ms| Duration::try_from_secs_f64(ms / 1000.).ok());
        if let Some(length) = length.filter(|length| !length.is_zero()) {
            item = item.duration(length);
        }
        if let Some(poster) = &self.poster {
            item = item.stand_in(ImageSource::path(poster));
        }
        item
    }
}

impl PreviewContent {
    fn of(attachment: &Attachment, media: &Media, downloads: &Downloads) -> Self {
        let guid = &attachment.guid;
        if let Some(path) = &attachment.local_path {
            // The error of a failed save or open is under the same guid and is not about this.
            return match path.to_str().filter(|p| p.starts_with("data:")) {
                None => Self::File(path.clone()),
                Some(url) => Self::DataUrl(url.to_owned()),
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

/// Whether `attachment` is one of the pictures and videos to preview.
pub fn shows(attachment: &Attachment) -> bool {
    !attachment.hidden && (attachment.mime.starts_with("image/") || attachment.mime.starts_with("video/"))
}

/// Everything `messages` has to preview, in their order.
pub fn previews(messages: &[Arc<Message>], media: &Media, downloads: &Downloads) -> Vec<Preview> {
    messages.iter().flat_map(|m| m.attachments.iter().filter_map(|a| Preview::of(m, a, media, downloads))).collect()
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
        let again = Media { failed: ["a".into()].into(), ..Media::default() };
        let downloads = Downloads::from([("a".into(), DownloadProgress { received: 1, total: Some(2) })]);
        assert_eq!(previews(&messages, &again, &downloads)[0].content, PreviewContent::Loading(Some(0.5)));
    }

    #[test]
    fn a_picture_without_a_file_is_its_bytes() {
        let media = Media::default();
        let bytes = file("a", "image/png", Some("data:image/png;base64,aGk="));
        let items = previews(&[message("m", vec![bytes])], &media, &Downloads::new());
        assert!(matches!(items[0].item().content, Content::Ready(Data::Bytes { bytes, .. }) if *bytes == *b"hi"));
        let broken = file("a", "image/png", Some("data:image/png;base64,?"));
        let items = previews(&[message("m", vec![broken])], &media, &Downloads::new());
        assert!(matches!(items[0].item().content, Content::Failed(_)));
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
        assert!(item.item().stand_in.is_some());
    }

    #[test]
    fn an_absurd_length_is_none() {
        for (ms, length) in [
            (1500., Some(Duration::from_millis(1500))),
            (0., None),
            (-1., None),
            (f64::MAX, None),
            (f64::INFINITY, None),
            (f64::NAN, None),
        ] {
            let clip = Attachment { duration_ms: Some(ms), ..file("v", "video/mp4", Some("/cache/v.mp4")) };
            let item = previews(&[message("m", vec![clip])], &Media::default(), &Downloads::new())[0].item();
            assert_eq!(item.duration, length, "{ms}");
        }
    }

    #[test]
    fn the_window_gets_the_state_and_what_is_known_of_the_item() {
        let known = Attachment { width: Some(30), height: Some(20), ..file("a", "image/heic", None) };
        let downloads = Downloads::from([("a".into(), DownloadProgress { received: 1, total: Some(4) })]);
        let item = previews(&[message("m", vec![known])], &Media::default(), &downloads)[0].item();
        assert!(matches!(item.content, Content::Loading(Some(part)) if part == 0.25));
        assert_eq!((item.id.as_ref(), item.mime.as_ref(), item.pixels), ("a", "image/heic", Some((30, 20))));
    }
}
