//! The picture that stands for a video in the thread.

use std::path::{Path, PathBuf};

/// The poster made of `video` before, `<guid>.poster.jpg` beside it. None is made here: that takes
/// a decoder kept apart from this process, for a file a stranger sent.
pub async fn video_poster(video: &Path, guid: &str) -> Option<PathBuf> {
    let poster = video.with_file_name(format!("{guid}.poster.jpg"));
    tokio::fs::try_exists(&poster).await.unwrap_or(false).then_some(poster)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_poster_is_the_one_there_and_none_is_made() {
        let dir = std::env::temp_dir().join(format!("messages-poster-{}-{}", std::process::id(), fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        std::fs::write(&video, b"clip").unwrap();
        assert_eq!(video_poster(&video, "one").await, None);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::write(dir.join("one.poster.jpg"), b"poster").unwrap();
        assert_eq!(video_poster(&video, "one").await, Some(dir.join("one.poster.jpg")));
        std::fs::remove_dir_all(&dir).ok();
    }
}
