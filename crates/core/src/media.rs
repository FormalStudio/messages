//! The picture that stands for a video in the thread, kept in the attachment cache for the next time.

use std::fs::File;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::attachments::file_of;

const QUALITY: u8 = 85;
const ENDING: &str = ".poster.jpg";
/// What all posters together take on disk, in bytes: several hundred at the size the thread shows.
const POSTERS_MAX: u64 = 64 << 20;

/// The poster in `dir` made before of the video that is attachment `guid`.
pub fn kept_poster(dir: &Path, guid: &str) -> impl Future<Output = Option<PathBuf>> + Send + use<> {
    let poster = file_of(dir, guid, ENDING);
    async move {
        let poster = poster.ok()?;
        tokio::task::spawn_blocking(move || {
            // Marked as used, which keeps it from being among the first to go.
            let file = File::options().append(true).open(&poster).ok()?;
            let _ = file.set_modified(SystemTime::now());
            Some(poster)
        })
        .await
        .ok()?
    }
}

/// A poster on disk, and the ones that went to make room for it.
#[derive(Debug)]
pub struct Kept {
    pub path: PathBuf,
    pub gone: Vec<PathBuf>,
}

/// Keeps `rgba`, opaque pixels of the given width and height, in `dir` as the poster of the video that
/// is attachment `guid`.
pub fn keep_poster(
    dir: &Path,
    guid: &str,
    (width, height): (u32, u32),
    rgba: Arc<[u8]>,
) -> impl Future<Output = io::Result<Kept>> + Send + use<> {
    let (poster, dir) = (file_of(dir, guid, ENDING), dir.to_owned());
    async move {
        let poster = poster?;
        tokio::task::spawn_blocking(move || {
            let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|p| &p[..3]).copied().collect();
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, QUALITY)
                .encode(&rgb, width, height, image::ExtendedColorType::Rgb8)
                .map_err(io::Error::other)?;
            std::fs::create_dir_all(&dir)?;
            // A half-written poster would be taken for a whole one the next time.
            let part = poster.with_extension(format!("{:x}.part", fastrand::u64(..)));
            let written = std::fs::write(&part, jpeg).and_then(|()| std::fs::rename(&part, &poster));
            if written.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            written?;
            Ok(Kept { gone: make_room(&dir, &poster, POSTERS_MAX), path: poster })
        })
        .await
        .map_err(io::Error::other)?
    }
}

/// Removes the posters in `dir` that were used the longest ago until the rest takes at most `max`
/// bytes. `newest` stays.
fn make_room(dir: &Path, newest: &Path, max: u64) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut posters: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(ENDING))
        .filter_map(|entry| {
            let info = entry.metadata().ok()?;
            Some((info.modified().ok()?, info.len(), entry.path()))
        })
        .collect();
    let mut total: u64 = posters.iter().map(|(_, bytes, _)| bytes).sum();
    posters.sort();
    let mut gone = Vec::new();
    for (_, bytes, poster) in posters {
        if total <= max {
            break;
        }
        if poster != newest && std::fs::remove_file(&poster).is_ok() {
            total -= bytes;
            gone.push(poster);
        }
    }
    gone
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn a_poster_is_kept_in_the_cache() {
        let dir = crate::testing::temp_dir("poster").join("attachments");
        assert_eq!(kept_poster(&dir, "one").await, None);
        let red: Arc<[u8]> = [200, 0, 0, 255].repeat(16 * 8).into();
        let kept = keep_poster(&dir, "one", (16, 8), red.clone()).await.unwrap().path;
        assert_eq!(kept, dir.join("one.poster.jpg"));
        assert_eq!(kept_poster(&dir, "one").await, Some(kept.clone()));
        assert_eq!(kept_poster(&dir, "two").await, None);
        let picture = image::open(&kept).unwrap().to_rgb8();
        assert_eq!(picture.dimensions(), (16, 8));
        assert!(picture.get_pixel(8, 4).0[0] > 180 && picture.get_pixel(8, 4).0[1] < 30);

        assert!(keep_poster(&dir, "two", (16, 9), red.clone()).await.is_err(), "fewer pixels than it says");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing half-written stays");

        assert!(keep_poster(&dir, "../out", (16, 8), red).await.is_err(), "an id that leads out of the cache");
        assert!(!dir.join("../out.poster.jpg").exists());
        std::fs::write(dir.join("../out.poster.jpg"), b"someone's").unwrap();
        assert_eq!(kept_poster(&dir, "../out").await, None);
    }

    #[tokio::test]
    async fn the_posters_used_the_longest_ago_make_room() {
        let dir = crate::testing::temp_dir("posters");
        let at = |name: &str| dir.join(format!("{name}.poster.jpg"));
        for (age, name) in ["new", "b", "c", "a"].into_iter().enumerate() {
            std::fs::write(at(name), [0; 10]).unwrap();
            let used = SystemTime::now() - Duration::from_secs(60 * (age as u64 + 1));
            File::options().append(true).open(at(name)).unwrap().set_modified(used).unwrap();
        }
        std::fs::write(dir.join("video.mp4"), [0; 100]).unwrap();
        assert!(make_room(&dir, &at("new"), 40).is_empty());
        assert!(kept_poster(&dir, "a").await.is_some(), "shown again");
        assert_eq!(make_room(&dir, &at("new"), 25), [at("c"), at("b")]);
        assert_eq!(make_room(&dir, &at("new"), 5), [at("a")], "never the one just made");
        assert!(at("new").exists() && dir.join("video.mp4").exists());
    }
}
