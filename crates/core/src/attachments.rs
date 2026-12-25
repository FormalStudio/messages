//! The attachment cache both servers download into, and the pictures cut for avatars.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::dedupe::{cached_file, cached_file_blocking, share_by_content};
use crate::image::{is_heif, picture_decoder, picture_to_png, square_to_png};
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
        // A backslash separates folders on Windows.
        Some(index) if base[..index].bytes().any(|byte| byte != b'.') && !base[index..].contains('\\') => {
            &base[index..]
        }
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

/// Whether a server may send another file than the one in chat.db, with a size nobody knows before.
pub(crate) fn may_be_converted(name: Option<&str>, mime: Option<&str>) -> bool {
    let name = name.unwrap_or_default().to_lowercase();
    // BlueBubbles lists a photo it converts as `IMG_1.HEIC.jpeg`, still with the size of the HEIC.
    let ext = extname(name.strip_suffix(".jpeg").unwrap_or(&name));
    let mime = mime.unwrap_or_default().to_lowercase();
    matches!(ext, ".heic" | ".heif" | ".heics" | ".tif" | ".tiff" | ".caf")
        || ["image/heic", "image/heif", "image/tiff", "audio/x-caf"].iter().any(|kind| mime.starts_with(kind))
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
}

/// Ends a download, also one that panicked.
struct End {
    cache: Arc<AttachmentCache>,
    guid: String,
    progress: OnProgress,
}

impl Drop for End {
    fn drop(&mut self) {
        // Before the entry goes: after it a new download can start and tell of itself.
        (self.progress)(None);
        self.cache.downloads.lock().remove(&self.guid);
    }
}

/// The file in `dir` named by an id from the server and `rest`. An error for an id that is no plain
/// name, since it could lead out of `dir`.
pub(crate) fn file_of(dir: &Path, id: &str, rest: &str) -> std::io::Result<PathBuf> {
    let mut parts = Path::new(id).components();
    let is_name = matches!((parts.next(), parts.next()), (Some(Component::Normal(name)), None) if name == id);
    if !is_name || id.contains(['/', '\\', '\0']) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the server's id cannot name a file"));
    }
    Ok(dir.join(format!("{id}{rest}")))
}

fn io_error(err: std::io::Error) -> TransportError {
    TransportError::Network(err.to_string())
}

impl AttachmentCache {
    pub(crate) fn new(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self { dir, downloads: Mutex::new(HashMap::new()) })
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// The ones of `wanted` that are here already, all looked up in one blocking call.
    pub(crate) async fn resolve(&self, wanted: Vec<(String, DownloadPlan)>) -> HashMap<String, PathBuf> {
        if wanted.is_empty() {
            return HashMap::new();
        }
        let candidates: Vec<(String, PathBuf)> = wanted
            .into_iter()
            .filter_map(|(guid, plan)| Some((file_of(&self.dir, &guid, &plan.extension).ok()?, guid)))
            .map(|(path, guid)| (guid, path))
            .collect();
        tokio::task::spawn_blocking(move || {
            candidates.into_iter().filter_map(|(guid, path)| Some((guid, cached_file_blocking(&path)?))).collect()
        })
        .await
        .unwrap_or_default()
    }

    /// Every entry ends up as a link to a file named by its content, so the same
    /// GIF sent forty times is one file and one decode, and that shared path is returned.
    pub(crate) async fn fetch(
        self: &Arc<Self>,
        source: Arc<dyn AttachmentSource>,
        guid: &str,
        options: AttachmentPathOptions,
        progress: OnProgress,
    ) -> TransportResult<PathBuf> {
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
                        let _end = End { cache: cache.clone(), guid: wanted.clone(), progress: progress.clone() };
                        cache.fill(&*source, &wanted, plan, &progress).await
                    });
                    let job =
                        async move { task.await.unwrap_or_else(|err| Err(TransportError::Network(err.to_string()))) }
                            .boxed()
                            .shared();
                    downloads.insert(guid.to_owned(), job.clone());
                    job
                }
            }
        };
        job.await
    }

    async fn fill(
        &self,
        source: &dyn AttachmentSource,
        guid: &str,
        plan: DownloadPlan,
        progress: &OnProgress,
    ) -> TransportResult<PathBuf> {
        let path = file_of(&self.dir, guid, &plan.extension).map_err(io_error)?;
        match cached_file(&path).await {
            Some(existing) if existing != path => return Ok(existing),
            Some(_) => {}
            None => self.download(source, guid, &path, &plan, progress).await?,
        }
        share_by_content(&path, &plan.extension).await.map_err(io_error)
    }

    /// A sticker comes down as the original HEIC and is decoded here, alpha and all;
    /// when that cannot happen the server's flattened JPEG is taken instead.
    async fn download(
        &self,
        source: &dyn AttachmentSource,
        guid: &str,
        path: &Path,
        plan: &DownloadPlan,
        progress: &OnProgress,
    ) -> TransportResult<()> {
        tokio::fs::create_dir_all(&self.dir).await.map_err(io_error)?;
        let mut part = path.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        let decoder = picture_decoder().filter(|_| plan.sticker);
        source.download(guid, decoder.is_some() || !plan.sticker && plan.original, &part, progress).await?;
        if let Some(decoder) = decoder {
            let mut head = Vec::with_capacity(16);
            if let Ok(file) = tokio::fs::File::open(&part).await {
                let _ = file.take(16).read_to_end(&mut head).await;
            }
            if is_heif(&head) {
                let mut png = part.as_os_str().to_owned();
                png.push(".png");
                let png = PathBuf::from(png);
                if picture_to_png(decoder, &part, &png).await {
                    tokio::fs::rename(&png, &part).await.map_err(io_error)?;
                } else {
                    source.download(guid, false, &part, progress).await?;
                }
            }
        }
        tokio::fs::rename(&part, path).await.map_err(io_error)
    }
}

/// Counts what came in, and says when it is time to tell.
struct Meter {
    at: DownloadProgress,
    told: Instant,
}

impl Meter {
    fn add(&mut self, bytes: usize, now: Instant) -> Option<DownloadProgress> {
        self.at.received += bytes as u64;
        let due = now.duration_since(self.told) >= PROGRESS_EVERY || Some(self.at.received) == self.at.total;
        due.then(|| {
            self.told = now;
            self.at
        })
    }
}

/// Streams straight to disk: the warm pass fetches sixty megabyte videos in the background.
pub(crate) async fn stream_to(
    response: reqwest::Response,
    target: &Path,
    progress: &OnProgress,
    network: impl Fn(reqwest::Error) -> TransportError,
) -> TransportResult<()> {
    let mut meter =
        Meter { at: DownloadProgress { received: 0, total: response.content_length() }, told: Instant::now() };
    progress(Some(meter.at));
    let file = tokio::fs::File::create(target).await.map_err(io_error)?;
    let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(&network)?;
        writer.write_all(&chunk).await.map_err(io_error)?;
        if let Some(at) = meter.add(chunk.len(), Instant::now()) {
            progress(Some(at));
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

/// The square cut of the photo at `source` is what the window shows. None when there is none to be
/// made of it, or no decoder.
pub(crate) async fn write_square(source: &Path, square: &Path) -> Option<String> {
    square_to_png(picture_decoder()?, source, THUMBNAIL_SIDE, square).await.then(|| path_string(square))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Source {
        fails: bool,
        panics: bool,
        go: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl AttachmentSource for Source {
        async fn download(
            &self,
            _guid: &str,
            _original: bool,
            target: &Path,
            progress: &OnProgress,
        ) -> TransportResult<()> {
            progress(Some(DownloadProgress { received: 1, total: Some(4) }));
            self.go.acquire().await.unwrap().forget();
            assert!(!self.panics, "a download that panics");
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
        (
            told,
            Arc::new(move |progress: Option<DownloadProgress>| {
                list.lock().push(progress.map(|progress| progress.received))
            }),
        )
    }

    #[tokio::test]
    async fn a_download_tells_its_first_caller_how_far_it_is_and_when_it_is_over() {
        for (fails, panics) in [(false, false), (true, false), (true, true)] {
            let cache = AttachmentCache::new(std::env::temp_dir().join(format!(
                "messages-progress-{}-{fails}-{panics}-{}",
                std::process::id(),
                fastrand::u64(..)
            )));
            let source = Arc::new(Source { fails, panics, go: tokio::sync::Semaphore::new(0) });
            let options = || AttachmentPathOptions { name: Some("a.bin".into()), ..Default::default() };
            let ((first, tell_first), (second, tell_second)) = (listener(), listener());
            let go = async {
                while first.lock().is_empty() {
                    tokio::task::yield_now().await;
                }
                source.go.add_permits(1);
            };
            let (one, two, ()) = tokio::join!(
                cache.fetch(source.clone(), "a", options(), tell_first),
                cache.fetch(source.clone(), "a", options(), tell_second),
                go
            );
            assert_eq!((one.is_err(), two.is_err()), (fails, fails));
            assert_eq!((first.lock().clone(), second.lock().clone()), (vec![Some(1), None], vec![]));
            assert!(cache.downloads.lock().is_empty());
            if !fails {
                let (again, tell_again) = listener();
                cache.fetch(source, "a", options(), tell_again).await.unwrap();
                assert!(again.lock().iter().all(Option::is_none), "a file that is here is not downloaded");
            }
            let _ = std::fs::remove_dir_all(cache.dir());
        }
    }

    #[test]
    fn a_download_is_told_of_now_and_then_and_when_it_is_whole() {
        let start = Instant::now();
        let mut meter = Meter { at: DownloadProgress { received: 0, total: Some(50) }, told: start };
        let told: Vec<_> = [30, 90, 120, 150, 230]
            .into_iter()
            .map(|ms| meter.add(10, start + Duration::from_millis(ms)).map(|at| at.received))
            .collect();
        assert_eq!(told, [None, None, Some(30), None, Some(50)]);
        let mut whole = Meter { at: DownloadProgress { received: 0, total: Some(10) }, told: start };
        assert_eq!(whole.add(10, start).map(|at| at.received), Some(10));
    }

    #[test]
    fn only_the_formats_a_server_converts_have_no_size_beforehand() {
        assert!(
            may_be_converted(Some("IMG_1.HEIC"), None)
                && may_be_converted(None, Some("image/heic-sequence"))
                && may_be_converted(Some("a.caf"), None)
        );
        assert!(
            may_be_converted(Some("IMG_1.HEIC.jpeg"), Some("image/jpeg"))
                && !may_be_converted(Some("a.jpeg"), Some("image/jpeg"))
        );
        assert!(
            !may_be_converted(Some("clip.mov"), Some("video/quicktime"))
                && !may_be_converted(Some("a.jpg"), Some("image/jpeg"))
        );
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

    #[tokio::test]
    async fn an_id_that_is_a_path_names_no_file() {
        let dir = Path::new("/cache");
        for id in ["../a", "..", ".", "", "/etc/a", "a/b", "a/", "./a", "a\\b", "..\\a", "a\0b"] {
            assert!(file_of(dir, id, ".jpg").is_err(), "{id:?}");
        }
        for id in ["at_0_1F2E", "1F2E:ABPerson", "a..b", ".a"] {
            assert_eq!(file_of(dir, id, ".jpg").unwrap(), dir.join(format!("{id}.jpg")));
        }

        let root = crate::testing::temp_dir("ids");
        let cache = AttachmentCache::new(root.join("attachments"));
        std::fs::write(root.join("mine.bin"), b"mine").unwrap();
        let source = Arc::new(Source { fails: false, panics: false, go: tokio::sync::Semaphore::new(1) });
        let options = AttachmentPathOptions { name: Some("a.bin".into()), ..Default::default() };
        assert!(cache.fetch(source, "../mine", options, Arc::new(|_| {})).await.is_err());
        assert_eq!(std::fs::read(root.join("mine.bin")).unwrap(), b"mine");
        let wanted = vec![("../mine".to_owned(), plan(true, ".bin", false))];
        assert!(cache.resolve(wanted).await.is_empty());
    }

    #[test]
    fn extname_matches_node() {
        assert_eq!(extname("a.tar.gz"), ".gz");
        assert_eq!(extname(".bashrc"), "");
        assert_eq!(extname("noext"), "");
        assert_eq!(extname("dir.d/file"), "");
        assert_eq!(extname("a.b\\..\\c"), "");
    }
}
