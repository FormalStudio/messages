//! Making a GIF small enough for Messages to send it as it is.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gif::{DisposalMethod, Encoder, Frame, Repeat};
use image::codecs::gif::GifDecoder;
use image::imageops::{FilterType, resize};
use image::{AnimationDecoder, ImageDecoder, Limits, RgbaImage};

use crate::image::{ImageSize, fit_inside};

/// Above Apple's high quality size limit Messages transcodes a GIF itself and
/// the other side gets a smeared, shrunken copy. The limit comes from Apple's
/// server bag (`hq-photo-size-limit`), so this stays under it with room to spare.
pub const SEND_BUDGET: u64 = 3 * 1024 * 1024;

/// (frame rate cap, longest side cap), gentlest first. Frames go before
/// pixels: a choppier GIF reads fine, a smaller one is what looked pixelated.
const STEPS: [(Option<u32>, Option<u32>); 9] = [
    (None, None),
    (Some(15), None),
    (Some(12), None),
    (Some(10), None),
    (Some(10), Some(400)),
    (Some(10), Some(360)),
    (Some(10), Some(320)),
    (Some(8), Some(280)),
    (Some(8), Some(240)),
];

/// A frame shown shorter than this is shown for `SLOW_MS`, as browsers do.
const SHORTEST_MS: u32 = 20;
const SLOW_MS: u32 = 100;
/// NeuQuant looks at one pixel in this many for the palette of a frame.
const PALETTE_SAMPLING: i32 = 10;

/// A GIF Messages will send as it is: `source` when it already fits the
/// budget, otherwise a re-encode in `dir` (a palette per frame, frames dropped
/// before pixels) reused across retries. `source` again when it cannot be read,
/// so a send never stalls on this.
pub async fn fit_for_send(source: &Path, dir: &Path) -> PathBuf {
    fitted(source, dir, SEND_BUDGET).await.unwrap_or_else(|| source.to_owned())
}

async fn fitted(source: &Path, dir: &Path, budget: u64) -> Option<PathBuf> {
    let length = tokio::fs::metadata(source).await.ok()?.len();
    let is_gif = source.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("gif"));
    if !is_gif || length <= budget {
        return None;
    }
    let target = dir.join(format!("{}-{length}.send.gif", source.file_stem()?.to_string_lossy()));
    if tokio::fs::metadata(&target).await.is_ok() {
        return Some(target);
    }
    tokio::fs::create_dir_all(dir).await.ok()?;
    let given_up = GivenUp::default();
    let (from, stop) = (source.to_owned(), given_up.0.clone());
    let small = tokio::task::spawn_blocking(move || shrink(&std::fs::read(from).ok()?, budget, &stop)).await.ok()??;
    // The same GIF can be on its way to two chats.
    let part = Part(target.with_extension(format!("{:x}.part", fastrand::u64(..))));
    tokio::fs::write(&part.0, small).await.ok()?;
    tokio::fs::rename(&part.0, &target).await.ok()?;
    Some(target)
}

/// Stops the encoder, which no dropped future ends, once nobody waits for it.
#[derive(Default)]
struct GivenUp(Arc<AtomicBool>);

impl Drop for GivenUp {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Gone with whoever was writing it, who can be given up on halfway.
struct Part(PathBuf);

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The first step that fits, or what the last one makes.
fn shrink(source: &[u8], budget: u64, stop: &AtomicBool) -> Option<Vec<u8>> {
    let (last, before) = STEPS.split_last()?;
    let budget = usize::try_from(budget).ok()?;
    for step in before {
        if let Encoded::Whole(small) = encode(source, *step, budget, stop)? {
            return Some(small);
        }
    }
    match encode(source, *last, usize::MAX, stop)? {
        Encoded::Whole(small) => Some(small),
        Encoded::TooLarge => None,
    }
}

enum Encoded {
    Whole(Vec<u8>),
    TooLarge,
}

/// `None` when `source` cannot be read or `stop` is set.
fn encode(source: &[u8], (fps, side): (Option<u32>, Option<u32>), budget: usize, stop: &AtomicBool) -> Option<Encoded> {
    let mut decoder = GifDecoder::new(std::io::Cursor::new(source)).ok()?;
    decoder.set_limits(Limits::default()).ok()?;
    let (width, height) = decoder.dimensions();
    let whole = ImageSize { width, height };
    let size = side.map_or(whole, |side| fit_inside(whole, side, side));
    let mut out = Writer::new(size)?;
    let every = fps.map_or(0, |fps| 1000 / fps);
    let (mut now, mut due) = (0u32, 0u32);
    let mut held: Option<(RgbaImage, u32)> = None;
    for frame in decoder.into_frames() {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let frame = frame.ok()?;
        let (ms, of) = frame.delay().numer_denom_ms();
        let shown = Some(ms.checked_div(of).unwrap_or(0)).filter(|ms| *ms >= SHORTEST_MS).unwrap_or(SLOW_MS);
        let start = now;
        now = now.saturating_add(shown);
        if let Some((_, length)) = held.as_mut().filter(|_| start < due) {
            *length = length.saturating_add(shown);
            continue;
        }
        due = start.saturating_add(every).saturating_sub(start.checked_rem(every).unwrap_or(0));
        let mut image = frame.into_buffer();
        if size != whole {
            image = resize(&image, size.width, size.height, FilterType::Lanczos3);
        }
        for pixel in image.pixels_mut() {
            // A GIF's pixel is there or it is not.
            pixel.0 = if pixel.0[3] < 128 { [0; 4] } else { [pixel.0[0], pixel.0[1], pixel.0[2], 255] };
        }
        if let Some((before, length)) = held.replace((image, shown)) {
            out.write(before, length, held.as_ref().map(|(next, _)| next))?;
        }
        if out.len() > budget {
            return Some(Encoded::TooLarge);
        }
    }
    let (image, length) = held?;
    out.write(image, length, None)?;
    if out.len() > budget { Some(Encoded::TooLarge) } else { Some(Encoded::Whole(out.finish()?)) }
}

/// Writes each frame as what changed since the one before.
struct Writer {
    encoder: Encoder<Vec<u8>>,
    size: (u16, u16),
    /// What the last frame leaves on screen.
    left: Option<RgbaImage>,
    /// Milliseconds the hundredths of a second written so far are behind by.
    behind: u32,
}

impl Writer {
    fn new(size: ImageSize) -> Option<Self> {
        let size = (u16::try_from(size.width).ok()?, u16::try_from(size.height).ok()?);
        let mut encoder = Encoder::new(Vec::new(), size.0, size.1, &[]).ok()?;
        encoder.set_repeat(Repeat::Infinite).ok()?;
        Some(Self { encoder, size, left: None, behind: 0 })
    }

    fn len(&self) -> usize {
        self.encoder.get_ref().len()
    }

    fn finish(self) -> Option<Vec<u8>> {
        self.encoder.into_inner().ok()
    }

    fn write(&mut self, image: RgbaImage, ms: u32, next: Option<&RgbaImage>) -> Option<()> {
        let mut pixels = image.as_raw().clone();
        if let Some(left) = &self.left {
            for (pixel, old) in pixels.as_chunks_mut::<4>().0.iter_mut().zip(left.as_raw().as_chunks::<4>().0) {
                if pixel == old {
                    *pixel = [0; 4];
                }
            }
        }
        // A frame draws over what is there and takes nothing away, so where the next one has a hole
        // this one has to go first.
        let cleared = next.is_some_and(|next| image.pixels().zip(next.pixels()).any(|(a, b)| a.0[3] > b.0[3]));
        let ms = ms.saturating_add(self.behind);
        self.behind = ms % 10;
        let mut frame = Frame::from_rgba_speed(self.size.0, self.size.1, &mut pixels, PALETTE_SAMPLING);
        frame.delay = u16::try_from(ms / 10).unwrap_or(u16::MAX);
        frame.dispose = if cleared { DisposalMethod::Background } else { DisposalMethod::Keep };
        self.encoder.write_frame(&frame).ok()?;
        self.left = (!cleared).then_some(image);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;

    /// A GIF of `frames`, each a whole picture shown for `ms`.
    fn gif(frames: &[RgbaImage], ms: u16) -> Vec<u8> {
        let (width, height) = frames[0].dimensions();
        let mut encoder = Encoder::new(Vec::new(), width as u16, height as u16, &[]).unwrap();
        for image in frames {
            let mut frame = Frame::from_rgba(width as u16, height as u16, &mut image.as_raw().clone());
            frame.delay = ms / 10;
            frame.dispose = DisposalMethod::Background;
            encoder.write_frame(&frame).unwrap();
        }
        encoder.into_inner().unwrap()
    }

    fn noise(side: u32, frames: usize) -> Vec<u8> {
        let mut random = fastrand::Rng::with_seed(7);
        let mut picture = || {
            RgbaImage::from_fn(side, side, |_, _| {
                let grey = random.u8(..) & 0xf0;
                Rgba([grey, grey, grey, 255])
            })
        };
        gif(&(0..frames).map(|_| picture()).collect::<Vec<_>>(), 30)
    }

    fn read(bytes: &[u8]) -> Vec<(RgbaImage, u32)> {
        let decoder = GifDecoder::new(std::io::Cursor::new(bytes)).unwrap();
        let frames = decoder.into_frames().collect_frames().unwrap();
        frames.into_iter().map(|f| (f.buffer().clone(), f.delay().numer_denom_ms().0)).collect()
    }

    fn whole(encoded: Option<Encoded>) -> Vec<u8> {
        match encoded {
            Some(Encoded::Whole(bytes)) => bytes,
            _ => panic!("not encoded"),
        }
    }

    /// A square that moves over nothing, and one over a ground that stays.
    #[test]
    fn frames_come_back_as_they_were_holes_and_all() {
        for ground in [Rgba([0, 0, 0, 0]), Rgba([10, 120, 200, 255])] {
            let frames: Vec<_> = (0..4)
                .map(|at| {
                    RgbaImage::from_fn(12, 6, |x, y| {
                        if (at * 2..at * 2 + 3).contains(&x) && y > 1 { Rgba([250, 40, 30, 255]) } else { ground }
                    })
                })
                .collect();
            let again = whole(encode(&gif(&frames, 50), (None, None), usize::MAX, &AtomicBool::new(false)));
            assert_eq!(read(&again), frames.into_iter().map(|f| (f, 50)).collect::<Vec<_>>(), "{ground:?}");
        }
    }

    #[test]
    fn dropped_frames_leave_the_length_and_a_side_is_scaled_down() {
        let source = noise(40, 20);
        let small = read(&whole(encode(&source, (Some(10), Some(20)), usize::MAX, &AtomicBool::new(false))));
        assert_eq!(small.iter().map(|f| f.1).sum::<u32>(), 600);
        assert!((5..=7).contains(&small.len()), "{} frames", small.len());
        assert_eq!(small[0].0.dimensions(), (20, 20));
    }

    #[test]
    fn it_ends_when_nobody_waits_and_reads_no_junk() {
        assert!(shrink(&noise(8, 2), 1, &AtomicBool::new(true)).is_none());
        assert!(shrink(b"GIF89a", 1, &AtomicBool::new(false)).is_none());
    }

    #[tokio::test]
    async fn one_over_the_budget_is_made_to_fit_and_reused() {
        let dir = std::env::temp_dir().join(format!("messages-gif-{}-{}", std::process::id(), fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let (source, out) = (dir.join("noise.gif"), dir.join("out"));
        let bytes = noise(48, 24);
        std::fs::write(&source, &bytes).unwrap();
        assert_eq!(fit_for_send(&source, &out).await, source, "under the budget it is sent as it is");
        let budget = bytes.len() as u64 / 2;
        let small = fitted(&source, &out, budget).await.unwrap();
        assert!(std::fs::metadata(&small).unwrap().len() <= budget);
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 1);
        assert_eq!(fitted(&source, &out, budget).await, Some(small));
        std::fs::remove_dir_all(&dir).ok();
    }
}
