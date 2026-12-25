//! The picture that stands for a video in the thread, kept beside the video for the next time.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const QUALITY: u8 = 85;

/// `<guid>.poster.jpg` beside the video.
fn poster_path(video: &Path, guid: &str) -> PathBuf {
    video.with_file_name(format!("{guid}.poster.jpg"))
}

/// The poster made of `video` before.
pub fn kept_poster(video: &Path, guid: &str) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let poster = poster_path(video, guid);
    async move { tokio::fs::try_exists(&poster).await.unwrap_or(false).then_some(poster) }
}

/// Keeps `rgba`, opaque pixels of the given width and height, as the poster of `video`.
pub fn keep_poster(
    video: &Path,
    guid: &str,
    (width, height): (u32, u32),
    rgba: Arc<[u8]>,
) -> impl Future<Output = io::Result<PathBuf>> + Send + use<> {
    let poster = poster_path(video, guid);
    async move {
        tokio::task::spawn_blocking(move || {
            let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|p| &p[..3]).copied().collect();
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, QUALITY)
                .encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
                .map_err(io::Error::other)?;
            // A half-written poster would be taken for a whole one the next time.
            let part = poster.with_extension(format!("{:x}.part", fastrand::u64(..)));
            let written = std::fs::write(&part, jpeg).and_then(|()| std::fs::rename(&part, &poster));
            if written.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            written.map(|()| poster)
        })
        .await
        .map_err(io::Error::other)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_poster_is_kept_beside_its_video() {
        let dir = std::env::temp_dir().join(format!("messages-poster-{}-{}", std::process::id(), fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let video = dir.join("clip.mp4");
        assert_eq!(kept_poster(&video, "one").await, None);
        let red: Arc<[u8]> = [200, 0, 0, 255].repeat(16 * 8).into();
        let kept = keep_poster(&video, "one", (16, 8), red.clone()).await.unwrap();
        assert_eq!(kept, dir.join("one.poster.jpg"));
        assert_eq!(kept_poster(&video, "one").await, Some(kept.clone()));
        assert_eq!(kept_poster(&video, "two").await, None);
        let picture = image::open(&kept).unwrap().to_rgb8();
        assert_eq!(picture.dimensions(), (16, 8));
        assert!(picture.get_pixel(8, 4).0[0] > 180 && picture.get_pixel(8, 4).0[1] < 30);

        assert!(keep_poster(&video, "two", (16, 9), red).await.is_err(), "fewer pixels than it says");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing half-written stays");
        std::fs::remove_dir_all(&dir).ok();
    }
}
