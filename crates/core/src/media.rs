//! Derived media the thread paints. Lives in core so it runs on the
//! runtime, off the GPUI thread. Stills are done in process with the `image`
//! crate; ffmpeg is only needed for video posters and HEIF. Every output is
//! written beside its source in the attachment cache and named from the shared
//! (SHA-1) file name, so identical attachments share one derived file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use image::AnimationDecoder;
use tokio::sync::{OnceCell, Semaphore};

/// Frame delays under this are shown at SLOW_FRAME, as browsers do.
pub const GIF_MIN_DELAY: Duration = Duration::from_millis(20);
pub const GIF_SLOW_FRAME: Duration = Duration::from_millis(100);
/// An ffmpeg run past this is killed: it holds one of the two slots, so a hang on a corrupt file would stall every preview.
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);

/// One animated GIF, decoded once per shared path. Frames are BGRA as GPUI's
/// `RenderImage` wants them. The desktop keeps these in a bounded LRU.
pub struct GifAnimation {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<GifFrame>,
}

pub struct GifFrame {
    pub bgra: Vec<u8>,
    pub delay: Duration,
}

impl GifAnimation {
    pub fn byte_size(&self) -> usize {
        self.frames.iter().map(|frame| frame.bgra.len()).sum()
    }
}

/// Serialises ffmpeg (two at a time app-wide) and runs each output file's job once however many callers ask.
pub struct MediaWorker {
    ffmpeg_available: bool,
    slot: Semaphore,
    inflight: parking_lot::Mutex<HashMap<PathBuf, Arc<OnceCell<Option<PathBuf>>>>>,
}

impl MediaWorker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            ffmpeg_available: which::which("ffmpeg").is_ok(),
            slot: Semaphore::new(2),
            inflight: parking_lot::Mutex::new(HashMap::new()),
        })
    }

    /// Runs `job` at most once per `target`, however many callers ask concurrently for the same output file.
    async fn once<Fut>(&self, target: &Path, job: Fut) -> Option<PathBuf>
    where
        Fut: std::future::Future<Output = Option<PathBuf>>,
    {
        let cell =
            { self.inflight.lock().entry(target.to_path_buf()).or_insert_with(|| Arc::new(OnceCell::new())).clone() };
        let result = cell.get_or_init(move || job).await.clone();
        self.inflight.lock().remove(target);
        result
    }

    /// Runs `command` in one of the two slots, killed after FFMPEG_TIMEOUT or when the caller drops the future.
    async fn run_ffmpeg(&self, mut command: tokio::process::Command, target: &Path) -> Option<PathBuf> {
        let _permit = self.slot.acquire().await.ok()?;
        let status = tokio::time::timeout(
            FFMPEG_TIMEOUT,
            command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).status(),
        )
        .await
        .ok()?
        .ok()?;
        if status.success() && tokio::fs::try_exists(target).await.unwrap_or(false) {
            Some(target.to_path_buf())
        } else {
            None
        }
    }

    /// Frame at 0.5 s, 640 px wide, `<attachments>/<guid>.poster.jpg`. Needs ffmpeg.
    pub async fn video_poster(&self, video: &Path, guid: &str) -> Option<PathBuf> {
        let target = video
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{guid}.poster.jpg"));
        if tokio::fs::try_exists(&target).await.unwrap_or(false) {
            return Some(target);
        }
        if !self.ffmpeg_available {
            return None;
        }
        let video = video.to_path_buf();
        let target_job = target.clone();
        self.once(&target, async move {
            let mut command = crate::process::async_command("ffmpeg");
            command
                .args(["-y", "-ss", "0.5", "-i"])
                .arg(&video)
                .args(["-frames:v", "1", "-vf", "scale=640:-1"])
                .arg(&target_job);
            self.run_ffmpeg(command, &target_job).await
        })
        .await
    }

    /// Every frame with its delay. None for a GIF with fewer than two frames, which is painted as a still.
    pub async fn decode_gif(&self, gif: &Path) -> Option<Arc<GifAnimation>> {
        let path = gif.to_path_buf();
        let animation = tokio::task::spawn_blocking(move || decode_gif_sync(&path)).await.ok()??;
        Some(Arc::new(animation))
    }
}

fn decode_gif_sync(path: &Path) -> Option<GifAnimation> {
    let file = std::fs::File::open(path).ok()?;
    let decoder = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file)).ok()?;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut frames = Vec::new();
    for frame in decoder.into_frames() {
        let frame = frame.ok()?;
        let (numer, denom) = frame.delay().numer_denom_ms();
        let delay_ms = numer.checked_div(denom).map_or(GIF_SLOW_FRAME.as_millis() as u32, |ms| ms.max(1));
        let delay = if delay_ms < GIF_MIN_DELAY.as_millis() as u32 {
            GIF_SLOW_FRAME
        } else {
            Duration::from_millis(delay_ms as u64)
        };
        let buffer = frame.into_buffer();
        width = buffer.width();
        height = buffer.height();
        let mut bgra = buffer.into_raw();
        for pixel in bgra.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        frames.push(GifFrame { bgra, delay });
    }
    if frames.len() < 2 {
        return None;
    }
    Some(GifAnimation { width, height, frames })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::GifEncoder;
    use image::{Frame, Rgba, RgbaImage};

    fn tempdir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("messages-media-test-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_gif(path: &Path, colors: &[[u8; 4]]) {
        let mut file = std::fs::File::create(path).unwrap();
        let mut encoder = GifEncoder::new(&mut file);
        for color in colors {
            let image = RgbaImage::from_pixel(2, 2, Rgba(*color));
            encoder.encode_frame(Frame::new(image)).unwrap();
        }
    }

    #[tokio::test]
    async fn decodes_multiple_frames_and_swaps_to_bgra() {
        let dir = tempdir();
        let path = dir.join("anim.gif");
        write_gif(&path, &[[255, 0, 0, 255], [0, 0, 255, 255]]);
        let worker = MediaWorker::new();
        let anim = worker.decode_gif(&path).await.unwrap();
        assert_eq!(anim.frames.len(), 2);
        assert_eq!(anim.width, 2);
        assert_eq!(anim.height, 2);
        // Frame 0 was solid red (255,0,0,255) RGBA; BGRA byte order reads blue,green,red,alpha.
        assert_eq!(&anim.frames[0].bgra[0..4], &[0, 0, 255, 255]);
    }

    #[tokio::test]
    async fn a_single_frame_gif_decodes_to_none_so_it_paints_as_a_still() {
        let dir = tempdir();
        let path = dir.join("still.gif");
        write_gif(&path, &[[10, 20, 30, 255]]);
        let worker = MediaWorker::new();
        assert!(worker.decode_gif(&path).await.is_none());
    }
}
