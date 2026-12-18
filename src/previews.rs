//! Preview images: fetched (or read from the disk), decoded and scaled on a
//! few worker threads, kept in a cache directory. A job that is no longer
//! wanted (the page changed) is dropped before it starts.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use slint::{Rgb8Pixel, SharedPixelBuffer};

pub enum Source {
    /// A Steam preview URL: asked for at the job's size.
    Url(String),
    File(PathBuf),
}

pub struct Job {
    /// What the result is for: an item id.
    pub id: u64,
    pub source: Source,
    /// Longest side in pixels.
    pub size: u32,
    /// Dropped unless this is still the active generation for its lane
    /// (`large_generation` when `large`, else `generation`; 0: never dropped).
    pub generation: u64,
    /// The side panel's picture rather than a grid cell's.
    pub large: bool,
    /// Every frame of an animated preview, not the first only.
    pub animate: bool,
}

pub struct Decoded {
    pub id: u64,
    pub generation: u64,
    pub large: bool,
    pub buffer: SharedPixelBuffer<Rgb8Pixel>,
    /// True when the source is an animated GIF (even if decoded statically).
    pub animated_source: bool,
    /// How long the first frame of an animated preview shows, in milliseconds.
    pub delay: u32,
    /// The rest of an animated preview (jobs that animate): frames the size
    /// of the first, each with how long it shows in milliseconds.
    pub frames: Vec<(SharedPixelBuffer<Rgb8Pixel>, u32)>,
}

struct Queue {
    jobs: VecDeque<Job>,
    closed: bool,
}

pub struct Previews {
    queue: Arc<Mutex<Queue>>,
    wake: Arc<Condvar>,
    in_flight: Arc<AtomicUsize>,
    pub generation: Arc<AtomicU64>,
    pub large_generation: Arc<AtomicU64>,
}

impl Drop for Previews {
    fn drop(&mut self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.closed = true;
        drop(queue);
        self.wake.notify_all();
    }
}

/// Configure glibc malloc before spawning worker threads so large image
/// buffers (`>= 64 KiB`) use direct `mmap`/`munmap` instead of fragmenting
/// per-thread heap arenas.
pub fn tune_allocator() {
    #[cfg(target_env = "gnu")]
    {
        const M_MMAP_THRESHOLD: i32 = -3;
        const M_ARENA_MAX: i32 = -8;
        unsafe extern "C" {
            fn mallopt(param: i32, value: i32) -> i32;
        }
        // SAFETY: standard glibc allocator hints called once at GUI startup before worker threads spawn.
        unsafe {
            mallopt(M_MMAP_THRESHOLD, 64 * 1024);
            mallopt(M_ARENA_MAX, 2);
        }
    }
}

/// Ask glibc to return freed heap pages (decoded frames, backdrops) to the OS.
pub fn trim_heap() {
    #[cfg(target_env = "gnu")]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: `malloc_trim(0)` is thread-safe in glibc and releases unused free chunks.
        unsafe {
            malloc_trim(0);
        }
    }
}

fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"))
        .join("we-linux/previews")
}

/// Read a file into a reusable scratch buffer to avoid allocating a fresh `Vec` per job.
fn read_file_into(path: &Path, buf: &mut Vec<u8>) -> Result<(), String> {
    buf.clear();
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if let Ok(meta) = file.metadata()
        && let Ok(len) = usize::try_from(meta.len())
    {
        buf.reserve(len);
    }
    file.read_to_end(buf).map_err(|e| e.to_string())?;
    Ok(())
}

/// A workshop preview as Steam has it (a 192-512 px GIF or JPEG; its image
/// server only pads on request, it does not scale up), cached by item id and
/// by its URL: an item whose preview was changed has another.
fn fetch_into(url: &str, id: u64, buf: &mut Vec<u8>) -> Result<(), String> {
    let cached = cache_dir().join(format!("{id}-{:016x}", crate::engine::fnv(url)));
    if read_file_into(&cached, buf).is_ok() && !buf.is_empty() {
        return Ok(());
    }
    buf.clear();
    let mut response = ureq::get(url).call().map_err(|e| e.to_string())?;
    response.body_mut().as_reader().take(MAX_FETCH_BYTES + 1).read_to_end(buf).map_err(|e| e.to_string())?;
    if buf.len() as u64 > MAX_FETCH_BYTES {
        buf.clear();
        return Err("preview exceeds size limit".into());
    }
    // Written whole: a grid cell and the side panel may fetch the same
    // preview at once, and neither reads half of the other's file.
    static PART: AtomicU64 = AtomicU64::new(0);
    let part = cache_dir().join(format!(
        "{id}.{}.{}.part",
        std::process::id(),
        PART.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::create_dir_all(cache_dir());
    if std::fs::write(&part, &*buf).and_then(|()| std::fs::rename(&part, &cached)).is_err() {
        let _ = std::fs::remove_file(&part);
        return Ok(());
    }
    // The item's earlier previews (and the ones kept by id alone before).
    let earlier = format!("{id}-");
    if let Ok(files) = std::fs::read_dir(cache_dir()) {
        for file in files.flatten().map(|f| f.path()) {
            let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let old = name == id.to_string() || (name.starts_with(&earlier) && !name.ends_with(".part"));
            if old && file != cached {
                let _ = std::fs::remove_file(&file);
            }
        }
    }
    Ok(())
}

/// Worker threads decoding previews (fewer threads keep glibc per-thread arenas lean).
const WORKERS: usize = 4;
/// What the frames of the side panel's animated preview may take, decoded (RGB8).
const ANIMATION_BYTES: usize = 4 << 20;
/// What the frames of a grid cell's may take: a screenful of cells plays (RGB8).
const CELL_ANIMATION_BYTES: usize = 512 << 10;
/// Cap animated cell frames so 512 KiB fits smooth playback even with large tiles.
const CELL_ANIMATION_MAX_SIDE: u32 = 160;
/// Maximum GIF frames decoded per preview.
const MAX_ANIMATION_FRAMES: usize = 60;
/// Dark theme tile background (#222222) for compositing any translucent preview pixels.
const BG_LUMA: u16 = 0x22;
/// Maximum raw preview size fetched from Steam (32 MiB).
const MAX_FETCH_BYTES: u64 = 32 << 20;
/// Drop a worker's scratch read buffer after this long with no jobs.
const WORKER_IDLE_SHRINK: Duration = Duration::from_secs(2);

fn scale_dims(w: u32, h: u32, max_side: u32) -> (u32, u32) {
    let longest = w.max(h);
    if longest <= max_side || max_side == 0 {
        return (w, h);
    }
    let scale = f64::from(max_side) / f64::from(longest);
    (((f64::from(w) * scale).round() as u32).max(1), ((f64::from(h) * scale).round() as u32).max(1))
}

/// Convert an RGBA image directly into a Slint RGB8 buffer, compositing any
/// non-opaque pixels onto the window background.
pub(crate) fn rgba_to_rgb_buffer(img: &image::RgbaImage) -> SharedPixelBuffer<Rgb8Pixel> {
    let (w, h) = img.dimensions();
    let mut buf = SharedPixelBuffer::<Rgb8Pixel>::new(w, h);
    let dst = buf.make_mut_bytes();
    let (src_chunks, _) = img.as_raw().as_chunks::<4>();
    let (dst_chunks, _) = dst.as_chunks_mut::<3>();
    for (src, dst) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
        let a = src[3];
        if a == 255 {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        } else {
            let a = u16::from(a);
            let inv = 255 - a;
            dst[0] = ((u16::from(src[0]) * a + BG_LUMA * inv) / 255) as u8;
            dst[1] = ((u16::from(src[1]) * a + BG_LUMA * inv) / 255) as u8;
            dst[2] = ((u16::from(src[2]) * a + BG_LUMA * inv) / 255) as u8;
        }
    }
    buf
}

fn dynamic_to_rgb_buffer(image: image::DynamicImage) -> SharedPixelBuffer<Rgb8Pixel> {
    match image {
        image::DynamicImage::ImageRgb8(rgb) => {
            SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(rgb.as_raw(), rgb.width(), rgb.height())
        }
        other => rgba_to_rgb_buffer(&other.to_rgba8()),
    }
}

enum GifDecode {
    Frames(Vec<(SharedPixelBuffer<Rgb8Pixel>, u32)>),
    Cancelled,
    Fallback,
}

fn thin_half(out: &mut Vec<(SharedPixelBuffer<Rgb8Pixel>, u32)>) {
    let old = std::mem::take(out);
    out.reserve(old.len().div_ceil(2));
    let mut iter = old.into_iter();
    while let Some((buf, mut delay)) = iter.next() {
        if let Some((_, next_delay)) = iter.next() {
            delay = delay.saturating_add(next_delay).min(1000);
        }
        out.push((buf, delay));
    }
}

/// Decode up to [`MAX_ANIMATION_FRAMES`] frames of a GIF into RGB8 buffers, all
/// at the size of the first and no larger than `size`. The byte budget is
/// enforced incrementally during decode: once adding a frame would exceed
/// `budget`, kept frames are thinned in place (folding their delays into the
/// kept neighbours) and the stride doubles so peak memory never exceeds `budget`.
fn animation(bytes: &[u8], size: u32, budget: usize, cancelled: &impl Fn() -> bool) -> GifDecode {
    use image::AnimationDecoder;
    if !bytes.starts_with(b"GIF8") {
        return GifDecode::Fallback;
    }
    let Ok(decoder) = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes)) else {
        return GifDecode::Fallback;
    };
    let mut out: Vec<(SharedPixelBuffer<Rgb8Pixel>, u32)> = Vec::new();
    let mut frame_bytes = 0usize;
    let mut dims = (0u32, 0u32);
    let mut stride = 1usize;

    for (index, frame) in decoder.into_frames().take(MAX_ANIMATION_FRAMES).enumerate() {
        if cancelled() {
            return GifDecode::Cancelled;
        }
        let Ok(frame) = frame else {
            break;
        };
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let delay = (numerator / denominator.max(1)).clamp(20, 1000);

        if index == 0 {
            let raw = frame.into_buffer();
            let (tw, th) = scale_dims(raw.width(), raw.height(), size);
            let scaled =
                if (tw, th) != raw.dimensions() { image::imageops::thumbnail(&raw, tw, th) } else { raw };
            let buf = rgba_to_rgb_buffer(&scaled);
            frame_bytes = buf.as_bytes().len().max(1);
            dims = (buf.width(), buf.height());
            out.push((buf, delay));
            if frame_bytes.saturating_mul(2) > budget {
                break;
            }
            continue;
        }

        if index % stride != 0 {
            if let Some(last) = out.last_mut() {
                last.1 = last.1.saturating_add(delay).min(1000);
            }
            continue;
        }

        while (out.len() + 1).saturating_mul(frame_bytes) > budget && out.len() >= 2 {
            thin_half(&mut out);
            stride = stride.saturating_mul(2);
        }
        if index % stride != 0 || (out.len() + 1).saturating_mul(frame_bytes) > budget {
            if let Some(last) = out.last_mut() {
                last.1 = last.1.saturating_add(delay).min(1000);
            }
            continue;
        }

        let raw = frame.into_buffer();
        let (tw, th) = scale_dims(raw.width(), raw.height(), size);
        let scaled =
            if (tw, th) != raw.dimensions() { image::imageops::thumbnail(&raw, tw, th) } else { raw };
        let buf = rgba_to_rgb_buffer(&scaled);
        if (buf.width(), buf.height()) != dims {
            if let Some(last) = out.last_mut() {
                last.1 = last.1.saturating_add(delay).min(1000);
            }
            continue;
        }
        out.push((buf, delay));
    }

    if out.is_empty() { GifDecode::Fallback } else { GifDecode::Frames(out) }
}

fn decode_bytes(job: &Job, bytes: &[u8], cancelled: &impl Fn() -> bool) -> Result<Decoded, String> {
    if cancelled() {
        return Err("cancelled".into());
    }
    let animated_source = bytes.starts_with(b"GIF8");
    if job.animate && animated_source {
        let (size, budget) = if job.large {
            (job.size, ANIMATION_BYTES)
        } else {
            (job.size.min(CELL_ANIMATION_MAX_SIDE), CELL_ANIMATION_BYTES)
        };
        match animation(bytes, size, budget, cancelled) {
            GifDecode::Cancelled => return Err("cancelled".into()),
            GifDecode::Frames(mut frames) => {
                let (first, first_delay) = frames.remove(0);
                let has_more = !frames.is_empty();
                return Ok(Decoded {
                    id: job.id,
                    generation: job.generation,
                    large: job.large,
                    buffer: first,
                    animated_source: has_more,
                    delay: if has_more { first_delay } else { 0 },
                    frames,
                });
            }
            GifDecode::Fallback => {}
        }
    }
    if cancelled() {
        return Err("cancelled".into());
    }
    let image = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let (tw, th) = scale_dims(image.width(), image.height(), job.size);
    let buffer = match image {
        image::DynamicImage::ImageRgb8(rgb) => {
            let scaled =
                if (tw, th) != rgb.dimensions() { image::imageops::thumbnail(&rgb, tw, th) } else { rgb };
            SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(scaled.as_raw(), scaled.width(), scaled.height())
        }
        other => {
            let scaled = if (tw, th) != (other.width(), other.height()) {
                other.thumbnail(job.size, job.size)
            } else {
                other
            };
            dynamic_to_rgb_buffer(scaled)
        }
    };
    Ok(Decoded {
        id: job.id,
        generation: job.generation,
        large: job.large,
        buffer,
        animated_source,
        delay: 0,
        frames: Vec::new(),
    })
}

fn decode(job: &Job, buf: &mut Vec<u8>, cancelled: &impl Fn() -> bool) -> Result<Decoded, String> {
    if cancelled() {
        return Err("cancelled".into());
    }
    match &job.source {
        Source::Url(url) => fetch_into(url, job.id, buf)?,
        Source::File(path) => read_file_into(path, buf)?,
    }
    decode_bytes(job, buf, cancelled)
}

fn is_stale(job: &Job, generation: &AtomicU64, large_generation: &AtomicU64) -> bool {
    if job.generation == 0 {
        return false;
    }
    let active =
        if job.large { large_generation.load(Ordering::Relaxed) } else { generation.load(Ordering::Relaxed) };
    job.generation != active
}

struct InFlightGuard<'a>(&'a AtomicUsize);

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.0.fetch_sub(1, Ordering::AcqRel) == 1 {
            trim_heap();
        }
    }
}

impl Previews {
    pub fn new(done: impl Fn(Decoded) + Send + Sync + 'static) -> Self {
        let queue = Arc::new(Mutex::new(Queue { jobs: VecDeque::new(), closed: false }));
        let wake = Arc::new(Condvar::new());
        let in_flight = Arc::new(AtomicUsize::new(0));
        let generation = Arc::new(AtomicU64::new(1));
        let large_generation = Arc::new(AtomicU64::new(1));
        let done = Arc::new(done);
        for n in 0..WORKERS {
            let (queue, wake, in_flight, generation, large_generation, done) = (
                queue.clone(),
                wake.clone(),
                in_flight.clone(),
                generation.clone(),
                large_generation.clone(),
                done.clone(),
            );
            std::thread::Builder::new()
                .name(format!("preview-{n}"))
                .spawn(move || {
                    let mut read_buf = Vec::new();
                    loop {
                        let job = {
                            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if q.closed {
                                    break None;
                                }
                                if let Some(job) = q.jobs.pop_front() {
                                    break Some(job);
                                }
                                if read_buf.capacity() > 0 {
                                    let (guard, timeout) = wake
                                        .wait_timeout(q, WORKER_IDLE_SHRINK)
                                        .unwrap_or_else(|e| e.into_inner());
                                    q = guard;
                                    if timeout.timed_out() && q.jobs.is_empty() && !q.closed {
                                        drop(q);
                                        read_buf = Vec::new();
                                        trim_heap();
                                        q = queue.lock().unwrap_or_else(|e| e.into_inner());
                                    }
                                } else {
                                    q = wake.wait(q).unwrap_or_else(|e| e.into_inner());
                                }
                            }
                        };
                        let Some(job) = job else {
                            return;
                        };
                        let _guard = InFlightGuard(&in_flight);
                        let stale = || is_stale(&job, &generation, &large_generation);
                        if !stale()
                            && let Ok(decoded) = decode(&job, &mut read_buf, &stale)
                            && !stale()
                        {
                            done(decoded);
                        }
                    }
                })
                .expect("preview thread");
        }
        Self { queue, wake, in_flight, generation, large_generation }
    }

    pub fn request(&self, job: Job) {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.closed {
            self.in_flight.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        queue.jobs.push_back(job);
        drop(queue);
        self.wake.notify_one();
    }

    /// Grid jobs queued before this are dropped; returns the generation new ones carry.
    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Side-panel jobs queued before this are dropped; returns the generation new ones carry.
    pub fn next_large_generation(&self) -> u64 {
        self.large_generation.fetch_add(1, Ordering::Relaxed) + 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn make_png(w: u32, h: u32, px: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbaImage::from_pixel(w, h, image::Rgba(px))
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    fn make_gif(w: u32, h: u32, count: usize, delay_ms: u32) -> Vec<u8> {
        use image::codecs::gif::GifEncoder;
        let mut bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut bytes);
            for i in 0..count {
                let c = ((i * 7) % 255) as u8;
                let img = image::RgbaImage::from_pixel(w, h, image::Rgba([c, 120, 200, 255]));
                let frame =
                    image::Frame::from_parts(img, 0, 0, image::Delay::from_numer_denom_ms(delay_ms, 1));
                enc.encode_frame(frame).unwrap();
            }
        }
        bytes
    }

    #[test]
    fn static_preview_decodes_to_scaled_rgb8_buffer() {
        let png = make_png(400, 200, [10, 20, 30, 255]);
        let job = Job {
            id: 1,
            source: Source::File(PathBuf::new()),
            size: 200,
            generation: 1,
            large: false,
            animate: true,
        };
        let decoded = decode_bytes(&job, &png, &|| false).unwrap();
        assert_eq!((decoded.buffer.width(), decoded.buffer.height()), (200, 100));
        assert_eq!(decoded.buffer.as_bytes().len(), 200 * 100 * 3);
        assert_eq!(&decoded.buffer.as_bytes()[..3], &[10, 20, 30]);
        assert!(!decoded.animated_source);
        assert!(decoded.frames.is_empty());
        assert_eq!(decoded.delay, 0);
    }

    #[test]
    fn incremental_gif_decode_respects_budget_and_frame_cap() {
        // 80 frames of 50x50 RGB8 (7500 bytes/frame).
        // Capped at MAX_ANIMATION_FRAMES (60) and thinned under a 60_000-byte budget (<= 8 frames).
        let gif = make_gif(50, 50, 80, 40);
        let budget = 60_000;
        let GifDecode::Frames(frames) = animation(&gif, 50, budget, &|| false) else {
            panic!("expected decoded gif frames");
        };
        assert!(frames.len() >= 2);
        let total_bytes: usize = frames.iter().map(|(b, _)| b.as_bytes().len()).sum();
        assert!(total_bytes <= budget, "total {total_bytes} exceeded budget {budget}");
        // Every frame is RGB8 (3 bytes/px) at 50x50.
        assert!(
            frames.iter().all(|(b, _)| b.width() == 50 && b.height() == 50 && b.as_bytes().len() == 7500)
        );
        // Thinning preserved delays: total duration across kept frames reflects the 60 decoded frames.
        let total_ms: u32 = frames.iter().map(|(_, d)| *d).sum();
        assert!(total_ms >= 60 * 40 - 40, "expected thinned delays to preserve timing, got {total_ms}ms");
    }

    #[test]
    fn gif_decode_stops_early_when_cancelled() {
        let gif = make_gif(32, 32, 20, 40);
        let cancel = AtomicBool::new(true);
        assert!(matches!(
            animation(&gif, 32, CELL_ANIMATION_BYTES, &|| cancel.load(Ordering::Relaxed)),
            GifDecode::Cancelled
        ));
    }

    #[test]
    fn large_generation_cancels_stale_large_jobs_independently_of_grid() {
        let grid_gen = AtomicU64::new(5);
        let large_gen = AtomicU64::new(2);

        let old_large = Job {
            id: 1,
            source: Source::File(PathBuf::new()),
            size: 300,
            generation: 1,
            large: true,
            animate: true,
        };
        let cur_large = Job {
            id: 1,
            source: Source::File(PathBuf::new()),
            size: 300,
            generation: 2,
            large: true,
            animate: true,
        };
        let cur_grid = Job {
            id: 2,
            source: Source::File(PathBuf::new()),
            size: 200,
            generation: 5,
            large: false,
            animate: true,
        };
        let pinned = Job {
            id: 3,
            source: Source::File(PathBuf::new()),
            size: 96,
            generation: 0,
            large: false,
            animate: false,
        };

        assert!(is_stale(&old_large, &grid_gen, &large_gen));
        assert!(!is_stale(&cur_large, &grid_gen, &large_gen));
        assert!(!is_stale(&cur_grid, &grid_gen, &large_gen));
        assert!(!is_stale(&pinned, &grid_gen, &large_gen));

        // Bumping grid generation does not cancel active large preview, and vice versa.
        grid_gen.fetch_add(1, Ordering::Relaxed);
        assert!(is_stale(&cur_grid, &grid_gen, &large_gen));
        assert!(!is_stale(&cur_large, &grid_gen, &large_gen));

        large_gen.fetch_add(1, Ordering::Relaxed);
        assert!(is_stale(&cur_large, &grid_gen, &large_gen));
    }

    #[test]
    fn read_file_into_reuses_buffer_and_budgets_match_limits() {
        assert_eq!(ANIMATION_BYTES, 4 << 20);
        assert_eq!(CELL_ANIMATION_BYTES, 512 << 10);
        assert_eq!(CELL_ANIMATION_MAX_SIDE, 160);

        let dir = std::env::temp_dir().join(format!("we-linux-previews-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let first = dir.join("a.bin");
        let second = dir.join("b.bin");
        std::fs::write(&first, vec![7u8; 4096]).unwrap();
        std::fs::write(&second, b"tiny").unwrap();

        let mut buf = Vec::new();
        read_file_into(&first, &mut buf).unwrap();
        assert_eq!(buf.len(), 4096);
        let cap_after_first = buf.capacity();
        assert!(cap_after_first >= 4096);

        read_file_into(&second, &mut buf).unwrap();
        assert_eq!(buf, b"tiny");
        assert_eq!(buf.capacity(), cap_after_first);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
