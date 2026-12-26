//! Background threads: decoding, downscaling, on-disk thumbnail cache.

use fast_image_resize as fr;
use image::{DynamicImage, ImageDecoder, ImageReader, metadata::Orientation};
use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::UNIX_EPOCH;

/// How many threads may prepare photos ahead at the same time.
const MAX_AHEAD: usize = 3;
/// Enough for the headers of almost any JPEG; the rest are read whole.
const JPEG_HEAD: u64 = 256 << 10;

#[derive(Clone, Copy)]
pub struct Job {
    pub photo: usize,
    pub level: usize,
    pub side: u32,
    pub rank: Rank,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Rank {
    /// Visible, or a thumbnail close to the screen.
    Now,
    /// Ahead of time: taken only when everything visible is already decoded.
    Ahead,
    /// The remaining thumbnails, when there is nothing better to do.
    Later,
}

/// Quality levels, see Photo::side().
pub const LEVELS: usize = 6;
const SIDES: [u32; 4] = [256, 512, 1024, 2048];
/// The level of an open photo: pixel for pixel as on the screen.
pub const FIT: usize = 4;
const CACHE_SMALL: u32 = 256;
const CACHE_BIG: u32 = 1024;

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct Photo {
    pub path: PathBuf,
    /// Size after the EXIF rotation.
    pub size: (u32, u32),
    key: String,
}

impl Photo {
    fn open(path: &Path) -> Res<Photo> {
        let ((w, h), orientation) = header(path)?;
        if w == 0 || h == 0 {
            return Err("empty picture".into());
        }
        use Orientation::*;
        let swap = matches!(
            orientation,
            Rotate90 | Rotate270 | Rotate90FlipH | Rotate270FlipH
        );
        let meta = fs::metadata(path)?;
        let mtime = meta.modified()?.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let full = fs::canonicalize(path)?;
        let id = format!("{}\0{}\0{}", full.display(), mtime, meta.len());
        Ok(Photo {
            path: path.to_path_buf(),
            size: if swap { (h, w) } else { (w, h) },
            key: format!("{:016x}", fnv1a(id.as_bytes())),
        })
    }

    pub fn native(&self) -> u32 {
        self.size.0.max(self.size.1)
    }

    /// The long side of a level. The last one is the original, the one before it fills the screen.
    pub fn side(&self, level: usize, screen: (f64, f64)) -> u32 {
        let side = match level {
            FIT => {
                let (w, h) = (self.size.0 as f64, self.size.1 as f64);
                let on_screen = w.max(h) * (screen.0 / w).min(screen.1 / h);
                (on_screen.round() as u32).max(SIDES[FIT - 1])
            }
            l => SIDES.get(l).copied().unwrap_or(u32::MAX),
        };
        side.min(self.native())
    }

    /// How much video memory a level takes together with its mipmaps.
    pub fn bytes(&self, level: usize, screen: (f64, f64)) -> u64 {
        let k = self.side(level, screen) as f64 / self.native() as f64;
        (self.size.0 as f64 * self.size.1 as f64 * k * k * 4.0 * 4.0 / 3.0) as u64
    }

    /// The smallest level that is enough for `want` screen pixels.
    pub fn level_for(&self, want: f64, screen: (f64, f64)) -> usize {
        let enough = |&l: &usize| {
            let side = self.side(l, screen);
            side == self.native() || side as f64 >= want
        };
        (0..LEVELS).find(enough).unwrap_or(LEVELS - 1)
    }
}

/// The image crate reads a JPEG to the end even for its size, so it gets only the beginning.
fn header(path: &Path) -> Res<((u32, u32), Orientation)> {
    fn info(r: impl BufRead + Seek) -> Res<((u32, u32), Orientation)> {
        let mut dec = ImageReader::new(r).with_guessed_format()?.into_decoder()?;
        Ok((dec.dimensions(), dec.orientation().unwrap_or(Orientation::NoTransforms)))
    }
    let mut head = Vec::new();
    fs::File::open(path)?.take(JPEG_HEAD).read_to_end(&mut head)?;
    if head.starts_with(&[0xff, 0xd8])
        && let Ok(found) = info(Cursor::new(&head))
    {
        return Ok(found);
    }
    info(BufReader::new(fs::File::open(path)?))
}

/// A decoder panic on a broken file becomes an ordinary error.
fn guarded<T>(f: impl FnOnce() -> Res<T> + std::panic::UnwindSafe) -> Res<T> {
    std::panic::catch_unwind(f).unwrap_or_else(|_| Err("decoder crashed".into()))
}

fn fnv1a(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf29ce484222325, |h, &c| (h ^ c as u64).wrapping_mul(0x100000001b3))
}

/// Reads the headers of all files in parallel. Returns the photos and a list of errors.
pub fn scan(args: &[PathBuf]) -> (Vec<Photo>, Vec<String>) {
    let mut files = Vec::new();
    let mut errors = Vec::new();
    for a in args {
        if a.is_dir() {
            match fs::read_dir(a) {
                Ok(dir) => {
                    let mut v: Vec<PathBuf> = dir
                        .flatten()
                        .map(|e| e.path())
                        .filter(|p| p.is_file() && is_image(p))
                        .collect();
                    v.sort_by_cached_key(|p| {
                        let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        // The name itself breaks ties such as "img1" and "img01".
                        (natural(&name), name)
                    });
                    files.append(&mut v);
                }
                Err(e) => errors.push(format!("{}: {e}", a.display())),
            }
        } else {
            files.push(a.clone());
        }
    }
    let chunk = files.len().div_ceil(8).max(1);
    let results: Vec<Res<Photo>> = std::thread::scope(|s| {
        let hs: Vec<_> = files
            .chunks(chunk)
            .map(|c| s.spawn(move || c.iter().map(|p| guarded(|| Photo::open(p))).collect::<Vec<_>>()))
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    let mut photos = Vec::new();
    for (path, r) in files.iter().zip(results) {
        match r {
            Ok(p) => photos.push(p),
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    (photos, errors)
}

/// Sort key matching the file manager: "photo 2" goes before "photo 10".
pub fn natural(name: &str) -> Vec<(bool, usize, String)> {
    let mut v: Vec<(bool, usize, String)> = Vec::new();
    for c in name.to_lowercase().chars() {
        let text = !c.is_ascii_digit();
        match v.last_mut() {
            Some(l) if l.0 == text => l.2.push(c),
            _ => v.push((text, 0, c.to_string())),
        }
    }
    for (text, len, s) in &mut v {
        if !*text {
            // Numbers compare by length without leading zeros, then by digits.
            *s = s.trim_start_matches('0').to_string();
            *len = s.len();
        }
    }
    v
}

/// For a click on a photo: its whole folder and the index of the photo in it.
pub fn scan_open(paths: &[PathBuf]) -> (Vec<Photo>, Option<usize>) {
    if let [file] = paths
        && !file.is_dir()
        && let Some(dir) = file.parent()
    {
        let (photos, _) = scan(&[dir.to_path_buf()]);
        if let Some(i) = photos.iter().position(|p| p.path == *file) {
            return (photos, Some(i));
        }
        let (photos, _) = scan(paths);
        let start = (!photos.is_empty()).then_some(0);
        return (photos, start);
    }
    (scan(paths).0, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_sort_like_in_file_manager() {
        let mut v = ["b1", "Фото 10.jpg", "a10b2", "фото 2.jpg", "a2", "a10b1", "a010b3", "1"];
        v.sort_by_cached_key(|n| natural(n));
        assert_eq!(v, ["1", "a2", "a10b1", "a10b2", "a010b3", "b1", "фото 2.jpg", "Фото 10.jpg"]);
    }

    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("riv-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn equal_numbers_have_a_stable_order() {
        let d = folder("order");
        for names in [["1.png", "01.png", "001.png"], ["001.png", "01.png", "1.png"]] {
            for n in names {
                let _ = fs::remove_file(d.join(n));
                image::RgbImage::new(8, 8).save(d.join(n)).unwrap();
            }
            let (photos, _) = scan(std::slice::from_ref(&d));
            let got: Vec<_> = photos.iter().map(|p| p.path.file_name().unwrap().to_str().unwrap()).collect();
            assert_eq!(got, ["001.png", "01.png", "1.png"]);
        }
        fs::remove_dir_all(d).unwrap();
    }

    /// Headers longer than JPEG_HEAD and files cut at any point: same size or an error, no panic.
    #[test]
    fn jpeg_headers_are_read_from_the_beginning() {
        let d = folder("headers");
        let mut jpeg = Vec::new();
        let img = image::RgbImage::new(300, 200);
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode_image(&img).unwrap();
        let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let f = d.join("a.jpg");
        for blocks in [0, 3, 4, 8] {
            let mut head = exif.to_vec();
            for _ in 0..blocks {
                head.extend([0xff, 0xe2, 0xff, 0xff]);
                head.resize(head.len() + 65533, 0);
            }
            let mut b = jpeg.clone();
            b.splice(2..2, head);
            fs::write(&f, b).unwrap();
            // Rotated by EXIF, hence the swapped sides.
            assert_eq!(Photo::open(&f).unwrap().size, (200, 300), "{blocks} blocks");
        }
        for n in 0..jpeg.len().min(900) {
            fs::write(&f, &jpeg[..n]).unwrap();
            assert!(Photo::open(&f).map_or(true, |p| p.size == (300, 200)), "cut at {n}");
        }
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn decoder_panic_is_an_error() {
        assert!(guarded(|| -> Res<()> { panic!("expected in this test") }).is_err());
    }

    #[test]
    fn covers_are_cut_to_one_shape() {
        let d = folder("cover");
        for (w, h, want) in [(90, 200, (90, 60)), (300, 60, (90, 60)), (1, 50, (1, 1))] {
            let p = d.join("a.png");
            image::RgbImage::new(w, h).save(&p).unwrap();
            let m = &cover(&p, &d, 1.5).unwrap()[0];
            assert_eq!(((m.w, m.h), m.data.len()), (want, (m.w * m.h * 4) as usize));
        }
        fs::write(d.join("bad.png"), "not a picture").unwrap();
        assert!(cover(&d.join("bad.png"), &d, 1.5).is_none());
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn hidden_files_are_skipped_unless_asked_for() {
        let d = folder("hidden");
        for n in ["a.png", ".b.png"] {
            image::RgbImage::new(8, 8).save(d.join(n)).unwrap();
        }
        assert_eq!(scan(std::slice::from_ref(&d)).0.len(), 1);
        let (photos, start) = scan_open(&[d.join(".b.png")]);
        assert_eq!((photos.len(), start), (1, Some(0)));
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn one_thumbnail_can_be_saved_by_several_threads() {
        let d = folder("saves");
        let f = d.join("key-1024");
        std::thread::scope(|s| {
            for _ in 0..6 {
                s.spawn(|| {
                    for _ in 0..50 {
                        save(&Mip { w: 200, h: 200, data: vec![255; 160_000] }, &f).unwrap();
                    }
                });
            }
        });
        assert_eq!(decode(&f, 200).unwrap().w, 200);
        fs::remove_dir_all(d).unwrap();
    }
}

pub fn is_image(p: &Path) -> bool {
    // Hidden files stay hidden, as in the file manager.
    if p.file_name().is_some_and(|n| n.as_encoded_bytes().starts_with(b".")) {
        return false;
    }
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "jpg" | "jpeg" | "jpe" | "jfif" | "png" | "webp")
}

pub struct Mip {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

pub struct Loaded {
    pub photo: usize,
    pub level: usize,
    pub side: u32,
    pub mips: Result<Vec<Mip>, String>,
}

#[derive(Default)]
struct Queue {
    /// In ascending priority: the next job is taken from the end.
    jobs: Vec<Job>,
    busy: HashSet<usize>,
    /// Jobs in progress by rank: Now and Ahead.
    now: usize,
    ahead: usize,
    /// Taken into work and not shown yet: do not load again.
    issued: HashSet<(usize, usize)>,
    stop: bool,
}

pub struct Loader {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    pub rx: Receiver<Loaded>,
}

impl Loader {
    pub fn new(
        photos: Arc<Vec<Photo>>,
        cache: PathBuf,
        max_side: u32,
        threads: usize,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Loader {
        let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        // A short queue of finished pictures keeps memory from growing.
        let (tx, rx) = sync_channel(4);
        for _ in 0..threads {
            let (shared, photos, cache) = (shared.clone(), photos.clone(), cache.clone());
            let (tx, wake) = (tx.clone(), wake.clone());
            std::thread::spawn(move || worker(&shared, &photos, &cache, max_side, tx, &*wake));
        }
        Loader { shared, rx }
    }

    /// Replaces the queue: outdated requests simply disappear.
    /// jobs go from the most important to the least important.
    pub fn request(&self, mut jobs: Vec<Job>) {
        jobs.reverse();
        {
            let mut q = self.shared.0.lock().unwrap();
            jobs.retain(|j| !q.issued.contains(&(j.photo, j.level)));
            q.jobs = jobs;
        }
        self.shared.1.notify_all();
    }

    /// The result is processed; it can be requested again if needed.
    pub fn done(&self, photo: usize, level: usize) {
        self.shared.0.lock().unwrap().issued.remove(&(photo, level));
    }

    pub fn idle(&self) -> bool {
        let q = self.shared.0.lock().unwrap();
        q.jobs.is_empty() && q.issued.is_empty()
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().stop = true;
        self.shared.1.notify_all();
    }
}

fn worker(
    shared: &(Mutex<Queue>, Condvar),
    photos: &[Photo],
    cache: &Path,
    max_side: u32,
    tx: SyncSender<Loaded>,
    wake: &dyn Fn(),
) {
    loop {
        let Job { photo, level, side, rank } = {
            let mut q = shared.0.lock().unwrap();
            loop {
                if q.stop {
                    return;
                }
                // One photo, one thread, so that it is not decoded twice.
                if let Some(i) = q
                    .jobs
                    .iter()
                    .rposition(|j| !q.busy.contains(&j.photo) && (j.rank != Rank::Ahead || (q.ahead < MAX_AHEAD && q.now == 0)))
                 {
                    let j = q.jobs.remove(i);
                    q.busy.insert(j.photo);
                    q.issued.insert((j.photo, j.level));
                    q.now += (j.rank == Rank::Now) as usize;
                    q.ahead += (j.rank == Rank::Ahead) as usize;
                    break j;
                }
                q = shared.1.wait(q).unwrap();
            }
        };
        let p = &photos[photo];
        let mips = guarded(|| load(p, side, cache, max_side)).map_err(|e| e.to_string());
        let sent = tx.send(Loaded { photo, level, side, mips });
        {
            let mut q = shared.0.lock().unwrap();
            q.busy.remove(&photo);
            q.now -= (rank == Rank::Now) as usize;
            q.ahead -= (rank == Rank::Ahead) as usize;
        }
        shared.1.notify_all();
        if sent.is_err() {
            return;
        }
        wake();
    }
}

fn load(p: &Photo, side: u32, cache: &Path, max_side: u32) -> Res<Vec<Mip>> {
    let side = side.min(max_side);
    if side > CACHE_BIG || p.native() <= CACHE_BIG {
        return mip_chain(shrink(decode(&p.path, side)?, side)?);
    }
    let file = |s: u32| cache.join(format!("{}-{s}", p.key));
    let from = if side <= CACHE_SMALL { CACHE_SMALL } else { CACHE_BIG };
    if let Ok(img) = decode(&file(from), from) {
        return mip_chain(shrink(img, side)?);
    }
    let big = shrink(decode(&p.path, CACHE_BIG)?, CACHE_BIG)?;
    let small = shrink(big.clone(), CACHE_SMALL)?;
    // The cache is optional, so a write error does not prevent showing the photo.
    let _ = save(&big, &file(CACHE_BIG));
    let _ = save(&small, &file(CACHE_SMALL));
    mip_chain(if side <= CACHE_SMALL { small } else { shrink(big, side)? })
}

/// A small picture for a folder cover, cut to the given width to height ratio.
/// The thumbnail cache is shared with the grid, so opening the folder later is faster.
pub fn cover(path: &Path, cache: &Path, aspect: f64) -> Option<Vec<Mip>> {
    let cut = || {
        let m = load(&Photo::open(path)?, 512, cache, u32::MAX)?.swap_remove(0);
        let (w, h) = (m.w as f64, m.h as f64);
        let (w, h) = ((h * aspect).min(w).round().max(1.0) as u32, (w / aspect).min(h).round().max(1.0) as u32);
        let (x, y, stride) = ((m.w - w) as usize / 2, (m.h - h) as usize / 2, m.w as usize * 4);
        let rows = m.data.chunks_exact(stride).skip(y).take(h as usize);
        let data = rows.flat_map(|r| &r[x * 4..(x + w as usize) * 4]).copied().collect();
        mip_chain(Mip { w, h, data })
    };
    guarded(cut).ok()
}

/// Decodes a JPEG already reduced: extra pixels are neither computed nor stored.
/// The long side is at least `side`, if the original allows. None: use the generic decoder.
fn decode_jpeg(bytes: &[u8], side: u32) -> Option<Mip> {
    use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
    use zune_core::options::JpegScale::*;
    let opts = DecoderOptions::default()
        .set_max_width(65535)
        .set_max_height(65535)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(bytes), opts);
    dec.decode_headers().ok()?;
    // The generic decoder converts CMYK and other rare formats to RGB itself.
    if !matches!(dec.input_colorspace()?, ColorSpace::YCbCr | ColorSpace::RGB | ColorSpace::Luma) {
        return None;
    }
    let info = dec.info()?;
    let (w, h) = (info.width as usize, info.height as usize);
    // Above a half a full decode is faster: it has a quicker inverse transform.
    let scale = [Eighth, Quarter, ThreeEighths, Half]
        .into_iter()
        .find(|s| w.max(h) * s.numerator() >= side as usize * s.denominator());
    let f = |v: usize| scale.map_or(v, |s| (v * s.numerator()).div_ceil(s.denominator())) as u32;
    let o = dec
        .exif()
        .and_then(|e| Orientation::from_exif_chunk(e))
        .unwrap_or(Orientation::NoTransforms);
    dec.set_options(opts.jpeg_set_scale(scale));
    let img = image::RgbaImage::from_raw(f(w), f(h), dec.decode().ok()?)?;
    let mut img = DynamicImage::from(img);
    img.apply_orientation(o);
    let img = img.into_rgba8();
    Some(Mip { w: img.width(), h: img.height(), data: img.into_raw() })
}

fn decode(path: &Path, side: u32) -> Res<Mip> {
    // Read the whole file: the format is detected by content, not by name.
    let bytes = fs::read(path)?;
    if bytes.starts_with(&[0xff, 0xd8])
        && let Some(m) = decode_jpeg(&bytes, side)
    {
        return Ok(m);
    }
    let mut r = ImageReader::new(Cursor::new(&bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(4 << 30);
    r.limits(limits);
    let mut dec = r.into_decoder()?;
    let o = dec.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec)?;
    img.apply_orientation(o);
    let img = img.into_rgba8();
    Ok(Mip { w: img.width(), h: img.height(), data: img.into_raw() })
}

impl Clone for Mip {
    fn clone(&self) -> Mip {
        Mip { w: self.w, h: self.h, data: self.data.clone() }
    }
}

fn shrink(m: Mip, side: u32) -> Res<Mip> {
    let max = m.w.max(m.h);
    if max <= side {
        return Ok(m);
    }
    let f = |v: u32| ((v as u64 * side as u64 + max as u64 / 2) / max as u64).max(1) as u32;
    resize(&m, f(m.w), f(m.h), fr::FilterType::CatmullRom)
}

fn resize(m: &Mip, w: u32, h: u32, filter: fr::FilterType) -> Res<Mip> {
    let src = fr::images::ImageRef::new(m.w, m.h, &m.data, fr::PixelType::U8x4)?;
    let mut dst = fr::images::Image::new(w, h, fr::PixelType::U8x4);
    let opaque = m.data.iter().skip(3).step_by(4).all(|&a| a == 255);
    let opts = fr::ResizeOptions::new()
        .resize_alg(fr::ResizeAlg::Convolution(filter))
        .use_alpha(!opaque);
    fr::Resizer::new().resize(&src, &mut dst, &opts)?;
    Ok(Mip { w, h, data: dst.into_vec() })
}

/// Downscaled copies for the GPU: without them small photos shimmer in motion.
fn mip_chain(base: Mip) -> Res<Vec<Mip>> {
    let mut v = vec![base];
    while let Some(m) = v.last() {
        if m.w.max(m.h) <= 16 {
            break;
        }
        let next = resize(m, (m.w / 2).max(1), (m.h / 2).max(1), fr::FilterType::Box)?;
        v.push(next);
    }
    Ok(v)
}

fn save(m: &Mip, path: &Path) -> Res<()> {
    let mut out = Vec::new();
    if m.data.iter().skip(3).step_by(4).all(|&a| a == 255) {
        let rgb: Vec<u8> = m.data.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90).encode(
            &rgb,
            m.w,
            m.h,
            image::ExtendedColorType::Rgb8,
        )?;
    } else {
        use image::ImageEncoder;
        image::codecs::png::PngEncoder::new(&mut out).write_image(
            &m.data,
            m.w,
            m.h,
            image::ExtendedColorType::Rgba8,
        )?;
    }
    // Write through a temporary file: an interrupted write leaves no broken cache.
    // The counter: two threads may save the same photo (a symlink, a reopened folder).
    static SAVES: AtomicU64 = AtomicU64::new(0);
    let n = SAVES.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{}-{n}", std::process::id()));
    fs::write(&tmp, &out)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
