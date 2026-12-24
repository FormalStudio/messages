//! The attachment cache both servers download into, and the pictures cut for avatars.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::dedupe::{cached_file, cached_file_blocking, share_by_content};
use crate::image::{heif_to_png, is_heif, square_thumbnail};
use crate::transport::{AttachmentPathOptions, DownloadProgress, OnProgress, TransportError, TransportResult};

pub(crate) const TRANSFER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const THUMBNAIL_SIDE: u32 = 256;
/// A download is told of this often at most: each time redraws something.
const PROGRESS_EVERY: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadPlan {
    /// The file as it is: everything but HEIC/HEIF/TIFF and CAF, and always for stickers.
    pub original: bool,
    /// Cache entry extension including the dot: `.jpg` for HEIC/TIFF, `.m4a` for CAF, `.png` for stickers.
    pub extension: String,
    pub sticker: bool,
}

/// Node's `path.extname`: from the last dot of the last segment, empty for a dotfile or no dot.
fn extname(name: &str) -> &str {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') {
        Some(index) if base[..index].bytes().any(|byte| byte != b'.') => &base[index..],
        _ => "",
    }
}

/// A server converts HEIC/HEIF/TIFF to JPEG and CAF to AAC only when it is not asked for the
/// original; everything else is byte-identical either way. A sticker is the exception: sips
/// flattens its alpha plane onto black, so the original is fetched and converted client-side,
/// and the entry is `.png` whatever the bytes turn out to be.
pub fn download_plan(name: Option<&str>, mime: Option<&str>, sticker: bool) -> DownloadPlan {
    if sticker {
        return DownloadPlan { original: true, extension: ".png".to_owned(), sticker: true };
    }
    let ext = name.map(|name| extname(name).to_lowercase()).unwrap_or_default();
    let is_image = mime.is_some_and(|mime| mime.starts_with("image/"));
    if matches!(ext.as_str(), ".heic" | ".heif" | ".tif" | ".tiff") {
        return DownloadPlan { original: false, extension: ".jpg".to_owned(), sticker: false };
    }
    if mime == Some("audio/x-caf") || ext == ".caf" {
        return DownloadPlan { original: false, extension: ".m4a".to_owned(), sticker: false };
    }
    DownloadPlan { original: !is_image, extension: ext, sticker: false }
}

/// Where the files come from.
#[async_trait]
pub(crate) trait AttachmentSource: Send + Sync + 'static {
    /// Without `original` the server may convert it to what every client can show.
    async fn download(&self, guid: &str, original: bool, target: &Path, progress: &OnProgress) -> TransportResult<()>;
}

type Download = Shared<BoxFuture<'static, TransportResult<PathBuf>>>;

pub(crate) struct AttachmentCache {
    dir: PathBuf,
    downloads: Mutex<HashMap<String, Download>>,
    ffmpeg: tokio::sync::OnceCell<bool>,
}

fn io_error(err: std::io::Error) -> TransportError {
    TransportError::Network(err.to_string())
}

impl AttachmentCache {
    pub(crate) fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self { dir, downloads: Mutex::new(HashMap::new()), ffmpeg: tokio::sync::OnceCell::new() })
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, guid: &str, extension: &str) -> PathBuf {
        self.dir.join(format!("{guid}{extension}"))
    }

    /// The ones of `wanted` that are here already, all looked up in one blocking call.
    pub(crate) async fn resolve(&self, wanted: Vec<(String, DownloadPlan)>) -> HashMap<String, PathBuf> {
        if wanted.is_empty() {
            return HashMap::new();
        }
        let candidates: Vec<(String, PathBuf)> =
            wanted.into_iter().map(|(guid, plan)| (self.path(&guid, &plan.extension), guid)).map(|(path, guid)| (guid, path)).collect();
        tokio::task::spawn_blocking(move || {
            candidates.into_iter().filter_map(|(guid, path)| Some((guid, cached_file_blocking(&path)?))).collect()
        })
        .await
        .unwrap_or_default()
    }

    /// Every entry ends up as a link to a file named by its content, so the same
    /// GIF sent forty times is one file and one decode, and that shared path is returned.
    pub(crate) async fn fetch(self: &Arc<Self>, source: Arc<dyn AttachmentSource>, guid: &str, options: AttachmentPathOptions, progress: OnProgress) -> TransportResult<PathBuf> {
        let plan = download_plan(options.name.as_deref(), options.mime.as_deref(), options.sticker);
        let job = {
            let mut downloads = self.downloads.lock();
            match downloads.get(guid) {
                Some(pending) => pending.clone(),
                None => {
                    let cache = self.clone();
                    let wanted = guid.to_owned();
                    // Spawned so a caller that goes away does not stall the others waiting on it.
                    let task = tokio::spawn(async move {
                        let result = cache.fill(&*source, &wanted, plan, &progress).await;
                        // Before the entry goes: after it a new download can start and tell of itself.
                        progress(None);
                        cache.downloads.lock().remove(&wanted);
                        result
                    });
                    let job = async move { task.await.unwrap_or_else(|err| Err(TransportError::Network(err.to_string()))) }.boxed().shared();
                    downloads.insert(guid.to_owned(), job.clone());
                    job
                }
            }
        };
        job.await
    }

    async fn fill(&self, source: &dyn AttachmentSource, guid: &str, plan: DownloadPlan, progress: &OnProgress) -> TransportResult<PathBuf> {
        let path = self.path(guid, &plan.extension);
        match cached_file(&path).await {
            Some(existing) if existing != path => return Ok(existing),
            Some(_) => {}
            None => self.download(source, guid, &path, &plan, progress).await?,
        }
        share_by_content(&path, &plan.extension).await.map_err(io_error)
    }

    async fn has_ffmpeg(&self) -> bool {
        *self.ffmpeg.get_or_init(|| async { tokio::task::spawn_blocking(|| which::which("ffmpeg").is_ok()).await.unwrap_or(false) }).await
    }

    /// A sticker comes down as the original HEIC and is decoded here, alpha and all;
    /// when that cannot happen the server's flattened JPEG is taken instead.
    async fn download(&self, source: &dyn AttachmentSource, guid: &str, path: &Path, plan: &DownloadPlan, progress: &OnProgress) -> TransportResult<()> {
        tokio::fs::create_dir_all(&self.dir).await.map_err(io_error)?;
        let mut part = path.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        let convert = plan.sticker && self.has_ffmpeg().await;
        source.download(guid, convert || plan.original, &part, progress).await?;
        if convert {
            let mut head = Vec::with_capacity(16);
            if let Ok(file) = tokio::fs::File::open(&part).await {
                let _ = file.take(16).read_to_end(&mut head).await;
            }
            if is_heif(&head) {
                let mut png = part.as_os_str().to_owned();
                png.push(".png");
                let png = PathBuf::from(png);
                if heif_to_png(&part, &png).await {
                    tokio::fs::rename(&png, &part).await.map_err(io_error)?;
                } else {
                    source.download(guid, false, &part, progress).await?;
                }
            }
        }
        tokio::fs::rename(&part, path).await.map_err(io_error)
    }
}

/// Streams straight to disk: the warm pass fetches sixty megabyte videos in the background.
pub(crate) async fn stream_to(
    response: reqwest::Response,
    target: &Path,
    progress: &OnProgress,
    network: impl Fn(reqwest::Error) -> TransportError,
) -> TransportResult<()> {
    let total = response.content_length();
    let mut received = 0;
    progress(Some(DownloadProgress { received, total }));
    let mut told = Instant::now();
    let file = tokio::fs::File::create(target).await.map_err(io_error)?;
    let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(&network)?;
        writer.write_all(&chunk).await.map_err(io_error)?;
        received += chunk.len() as u64;
        if told.elapsed() >= PROGRESS_EVERY || Some(received) == total {
            progress(Some(DownloadProgress { received, total }));
            told = Instant::now();
        }
    }
    writer.flush().await.map_err(io_error)?;
    writer.into_inner().sync_all().await.map_err(io_error)
}

pub(crate) fn avatars_beside(attachments: &Path) -> PathBuf {
    match attachments.parent() {
        Some(parent) => parent.join("avatars"),
        None => attachments.join("..").join("avatars"),
    }
}

pub(crate) fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The square cut is what the window shows. None when there is none to be made of these bytes.
pub(crate) async fn write_square(bytes: Vec<u8>, square: &Path) -> Option<String> {
    let png = tokio::task::spawn_blocking(move || square_thumbnail(&bytes, THUMBNAIL_SIDE)).await.ok().flatten()?;
    tokio::fs::write(square, png).await.ok()?;
    Some(path_string(square))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Source {
        fails: bool,
        go: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl AttachmentSource for Source {
        async fn download(&self, _guid: &str, _original: bool, target: &Path, progress: &OnProgress) -> TransportResult<()> {
            progress(Some(DownloadProgress { received: 1, total: Some(4) }));
            self.go.acquire().await.unwrap().forget();
            if self.fails {
                return Err(TransportError::Network("gone".into()));
            }
            tokio::fs::write(target, b"file").await.map_err(io_error)
        }
    }

    type Told = Arc<Mutex<Vec<Option<u64>>>>;

    fn listener() -> (Told, OnProgress) {
        let told = Told::default();
        let list = told.clone();
        (told, Arc::new(move |progress: Option<DownloadProgress>| list.lock().push(progress.map(|progress| progress.received))))
    }

    #[tokio::test]
    async fn a_download_tells_its_first_caller_how_far_it_is_and_when_it_is_over() {
        for fails in [false, true] {
            let cache = AttachmentCache::new(std::env::temp_dir().join(format!("messages-progress-{}-{fails}-{}", std::process::id(), fastrand::u64(..))));
            let source = Arc::new(Source { fails, go: tokio::sync::Semaphore::new(0) });
            let options = || AttachmentPathOptions { name: Some("a.bin".into()), ..Default::default() };
            let ((first, tell_first), (second, tell_second)) = (listener(), listener());
            let go = async {
                while first.lock().is_empty() {
                    tokio::task::yield_now().await;
                }
                source.go.add_permits(1);
            };
            let (one, two, ()) =
                tokio::join!(cache.fetch(source.clone(), "a", options(), tell_first), cache.fetch(source.clone(), "a", options(), tell_second), go);
            assert_eq!((one.is_err(), two.is_err()), (fails, fails));
            assert_eq!((first.lock().clone(), second.lock().clone()), (vec![Some(1), None], vec![]));
            if !fails {
                let (again, tell_again) = listener();
                cache.fetch(source, "a", options(), tell_again).await.unwrap();
                assert!(again.lock().iter().all(Option::is_none), "a file that is here is not downloaded");
            }
            let _ = std::fs::remove_dir_all(cache.dir());
        }
    }

    #[test]
    fn a_fraction_takes_a_known_size() {
        let at = |received, total| DownloadProgress { received, total }.fraction();
        assert_eq!((at(1, Some(4)), at(9, Some(4)), at(1, None), at(0, Some(0))), (Some(0.25), Some(1.), None, None));
    }

    fn plan(original: bool, extension: &str, sticker: bool) -> DownloadPlan {
        DownloadPlan { original, extension: extension.to_owned(), sticker }
    }

    #[test]
    fn requests_a_converted_jpeg_for_a_heic_attachment() {
        assert_eq!(download_plan(Some("IMG_0001.HEIC"), Some("image/heic"), false), plan(false, ".jpg", false));
    }

    #[test]
    fn requests_a_converted_m4a_for_a_caf_audio_attachment() {
        assert_eq!(download_plan(Some("Audio Message.caf"), Some("audio/x-caf"), false), plan(false, ".m4a", false));
    }

    #[test]
    fn keeps_a_plain_png_as_is() {
        assert_eq!(download_plan(Some("photo.png"), Some("image/png"), false), plan(false, ".png", false));
    }

    #[test]
    fn requests_the_original_for_a_video_attachment() {
        assert_eq!(download_plan(Some("clip.mp4"), Some("video/mp4"), false), plan(true, ".mp4", false));
    }

    #[test]
    fn fetches_the_original_of_a_sticker_and_caches_it_as_png() {
        assert_eq!(download_plan(Some("08D7E2F1.heic.jpeg"), Some("image/jpeg"), true), plan(true, ".png", true));
    }

    #[test]
    fn handles_an_attachment_with_no_name_or_mime() {
        assert_eq!(download_plan(None, None, false), plan(true, "", false));
    }

    #[test]
    fn extname_matches_node() {
        assert_eq!(extname("a.tar.gz"), ".gz");
        assert_eq!(extname(".bashrc"), "");
        assert_eq!(extname("noext"), "");
        assert_eq!(extname("dir.d/file"), "");
    }
}
