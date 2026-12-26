//! Folders as tiles with covers under the path: how browser.rs looks.

use crate::gpu::{Gpu, Paint, Texture};
use crate::layout::Rect;
use crate::loader::{Mip, cover};
use crate::browser::Browser;
use crate::text::{Canvas, Color, Font};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};

const THREADS: usize = 4;
/// How many covers go to the GPU per frame, to avoid a stutter.
const UPLOADS: usize = 8;
/// Pictures and labels kept beyond the visible ones, for the way back.
const KEEP: usize = 300;
/// Width to height of a cover.
pub const ASPECT: f64 = 1.5;

/// The same as the background of the photos.
const BACK: Color = [18, 20, 24];
const TEXT: Color = [226, 229, 236];
const DIM: Color = [138, 145, 160];
/// Behind the selected path.
const MARK: Color = [50, 74, 116];
/// The typed text, in the colour of the frame.
const FOUND: Color = [130, 180, 255];

#[derive(Default)]
struct Queue {
    /// The next one is taken from the end.
    jobs: Vec<PathBuf>,
    /// Being decoded, or decoded and not yet picked up.
    busy: HashSet<PathBuf>,
    stop: bool,
}

type Shared = Arc<(Mutex<Queue>, Condvar)>;
type Wake = Arc<dyn Fn() + Send + Sync>;

fn worker(shared: Shared, cache: PathBuf, tx: Sender<(PathBuf, Option<Vec<Mip>>)>, wake: Wake) {
    loop {
        let path = {
            let mut q = shared.0.lock().unwrap();
            loop {
                if q.stop {
                    return;
                }
                if let Some(p) = q.jobs.pop() {
                    q.busy.insert(p.clone());
                    break p;
                }
                q = shared.1.wait(q).unwrap();
            }
        };
        let mips = cover(&path, &cache, ASPECT);
        if tx.send((path, mips)).is_err() {
            return;
        }
        wake();
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
struct Layout {
    cols: usize,
    /// Rows that fit completely. One more may peek out from below: there is something to scroll to.
    rows: usize,
    /// Size of a cover, the margin around it, the height of a line of text and its font.
    w: f64,
    h: f64,
    /// Where the tiles start, below the path.
    top: f64,
    gap: f64,
    line: f64,
    font: f64,
}

impl Layout {
    fn new(screen: (f64, f64), scale: f64) -> Layout {
        let (gap, line, font) = ((20.0 * scale).round(), (30.0 * scale).round(), 19.0 * scale);
        let cols = (((screen.0 - gap) / (260.0 * scale + gap)) as usize).max(1);
        let w = ((screen.0 - gap) / cols as f64 - gap).floor().max(1.0);
        let h = (w / ASPECT).round();
        let top = line + 1.5 * gap;
        let rows = (((screen.1 - top) / (h + line + gap)) as usize).max(1);
        Layout { cols, rows, w, h, top, gap, line, font }
    }

    /// The cover of the k-th tile counting from the first visible one.
    fn cover(&self, k: usize) -> Rect {
        let (col, row) = ((k % self.cols) as f64, (k / self.cols) as f64);
        Rect {
            x: self.gap + col * (self.w + self.gap),
            y: self.top + row * (self.h + self.line + self.gap),
            w: self.w,
            h: self.h,
        }
    }
}

pub struct Tiles {
    shared: Shared,
    done: Receiver<(PathBuf, Option<Vec<Mip>>)>,
    /// None: the photo cannot be read.
    covers: HashMap<PathBuf, Option<Texture>>,
    labels: HashMap<(String, Option<usize>), Texture>,
    header: Option<Texture>,
    /// The parts of the path on the screen: from, to, where they lead.
    links: Vec<(f64, f64, PathBuf)>,
    layout: Layout,
    /// The first visible row.
    top: usize,
}

impl Drop for Tiles {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().stop = true;
        self.shared.1.notify_all();
    }
}

fn texture(gpu: &Gpu, mips: Vec<Mip>) -> Texture {
    let mut u = gpu.upload(mips);
    gpu.step(&mut u, &mut { usize::MAX });
    u.finish()
}

impl Tiles {
    pub fn new(cache: &Path, screen: (f64, f64), scale: f64, wake: Wake) -> Tiles {
        let shared = Shared::default();
        let (tx, done) = channel();
        for _ in 0..THREADS {
            let (shared, cache, tx, wake) = (shared.clone(), cache.to_path_buf(), tx.clone(), wake.clone());
            std::thread::spawn(move || worker(shared, cache, tx, wake));
        }
        let layout = Layout::new(screen, scale);
        Tiles { shared, done, covers: HashMap::new(), labels: HashMap::new(), header: None, links: Vec::new(), layout, top: 0 }
    }

    pub fn cols(&self) -> usize {
        self.layout.cols
    }

    /// The input or the window has changed.
    pub fn update(&mut self, screen: (f64, f64), scale: f64) {
        self.header = None;
        let new = Layout::new(screen, scale);
        if new != self.layout {
            self.layout = new;
            self.labels.clear();
        }
    }

    /// The folder at a point of the screen.
    pub fn hit(&self, (x, y): (f64, f64), folders: usize) -> Option<usize> {
        let l = &self.layout;
        (0..l.cols * (l.rows + 1))
            .find(|&k| {
                let r = l.cover(k);
                x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h + l.line
            })
            .map(|k| k + self.top * l.cols)
            .filter(|&k| k < folders)
    }

    /// The part of the path at a point of the screen.
    pub fn link(&self, (x, y): (f64, f64)) -> Option<PathBuf> {
        if y >= self.layout.top - self.layout.gap / 2.0 {
            return None;
        }
        self.links.iter().find(|(a, b, _)| x >= *a && x < *b).map(|(_, _, dir)| dir.clone())
    }

    /// The path, the filter and the message.
    fn draw_header(&mut self, width: f64, font: &Font, p: &Browser) -> Mip {
        let l = self.layout;
        let (w, h, pad, size) = (width as f32, l.line as f32, l.gap as f32, l.font as f32);
        let mut c = Canvas::new(w as u32, h as u32, BACK, 255);
        let right = w - pad - font.width(size, p.note());
        c.text(font, size, (right, 0.0, h), p.note(), DIM);

        let caret = |c: &mut Canvas, x: f32, color| {
            let x = (x + size * 0.06) as i32;
            c.fill(x, (h * 0.18) as i32, (size * 0.1).round() as i32, (h * 0.64) as i32, color);
        };
        let edge = (size * 0.2).round();
        self.links.clear();
        if let Some(text) = &p.edit {
            let text = font.fit(size, text, right - 2.0 * pad, true);
            let end = pad + font.width(size, &text);
            if p.marked {
                c.fill((pad - edge) as i32, 0, (end - pad + 2.0 * edge) as i32, h as i32, MARK);
            }
            c.text(font, size, (pad, 0.0, h), &text, TEXT);
            caret(&mut c, end, FOUND);
            if text.is_empty() {
                c.text(font, size, (pad + size * 0.4, 0.0, h), "path to a folder", DIM);
            }
            return c.finish();
        }

        const ARROW: &str = "  ›  ";
        let arrow = font.width(size, ARROW);
        let filter = if p.filter.is_empty() { 0.0 } else { arrow + font.width(size, &p.filter) + size };
        let mut path = p.path();
        // The nearest folders matter more than the beginning of a long path.
        let long = |path: &[(String, PathBuf)]| path.iter().map(|(n, _)| font.width(size, n) + arrow).sum::<f32>();
        while path.len() > 1 && pad + long(&path) + filter > right - pad {
            path.remove(0);
        }
        let mut x = pad;
        if p.marked {
            let end = (pad + long(&path) - arrow).min(right - pad - filter);
            c.fill((pad - edge) as i32, 0, (end - pad + 2.0 * edge) as i32, h as i32, MARK);
        }
        let last = path.len() - 1;
        for (i, (name, dir)) in path.into_iter().enumerate() {
            let name = font.fit(size, &name, right - pad - filter - x, false);
            c.text(font, size, (x, 0.0, h), &name, if i == last || p.marked { TEXT } else { DIM });
            let end = x + font.width(size, &name);
            self.links.push(((x - arrow / 2.0) as f64, (end + arrow / 2.0) as f64, dir));
            x = end;
            if i < last || filter > 0.0 {
                c.text(font, size, (x, 0.0, h), ARROW, DIM);
                x += arrow;
            }
        }
        if filter > 0.0 {
            c.text(font, size, (x, 0.0, h), &p.filter, FOUND);
            caret(&mut c, x + font.width(size, &p.filter), FOUND);
        }
        c.finish()
    }

    /// true: there are more finished covers to show.
    fn receive(&mut self, gpu: &Gpu) -> bool {
        for _ in 0..UPLOADS {
            let Ok((path, mips)) = self.done.try_recv() else { return false };
            self.shared.0.lock().unwrap().busy.remove(&path);
            self.covers.insert(path, mips.map(|m| texture(gpu, m)));
        }
        true
    }

    /// Asks for the covers that are visible now. Outdated requests simply disappear.
    fn request(&mut self, visible: &[PathBuf]) {
        let mut q = self.shared.0.lock().unwrap();
        let missing = |p: &&PathBuf| !self.covers.contains_key(*p) && !q.busy.contains(*p);
        let jobs = visible.iter().rev().filter(missing).cloned().collect();
        q.jobs = jobs;
        drop(q);
        self.shared.1.notify_all();
    }

    /// true: another frame is needed right after this one.
    pub fn render(
        &mut self,
        gpu: &mut Gpu,
        view: &wgpu::TextureView,
        screen: (f64, f64),
        font: &Font,
        p: &Browser,
    ) -> bool {
        let more = self.receive(gpu);
        let l = self.layout;
        let row = p.selected.unwrap_or(0) / l.cols;
        let last = p.len().div_ceil(l.cols).saturating_sub(l.rows);
        self.top = self.top.clamp((row + 1).saturating_sub(l.rows), row).min(last);
        let first = self.top * l.cols;
        let visible: Vec<_> = (first..p.len().min(first + l.cols * (l.rows + 1))).map(|k| p.folder(k)).collect();

        let size = l.font as f32;
        for f in &visible {
            let key = (f.name.clone(), f.photos);
            self.labels.entry(key).or_insert_with(|| {
                let mut c = Canvas::new(l.w as u32, l.line as u32, BACK, 255);
                let n = f.photos.map_or(String::new(), |n| n.to_string());
                let (w, h) = (l.w as f32, l.line as f32);
                let right = w - font.width(size, &n);
                c.text(font, size, (right, 0.0, h), &n, DIM);
                let name = font.fit(size, &f.name, right - size * 0.6, false);
                c.text(font, size, (0.0, 0.0, h), &name, TEXT);
                texture(gpu, vec![c.finish()])
            });
        }
        if self.header.is_none() {
            let m = self.draw_header(screen.0, font, p);
            self.header = Some(texture(gpu, vec![m]));
        }

        let mut items: Vec<(Rect, f32, Paint)> = Vec::new();
        // The thickness of the frame; labels start below it.
        let t = (l.gap * 0.2).round();
        for (k, f) in visible.iter().enumerate() {
            let r = l.cover(k);
            if p.selected == Some(first + k) {
                items.push((Rect { x: r.x - t, y: r.y - t, w: r.w + 2.0 * t, h: r.h + 2.0 * t }, 1.0, Paint::Frame));
            }
            items.push((r, 1.0, Paint::Loading));
            // Four pictures side by side, or a single one.
            let side = if f.covers.len() == 4 { 2 } else { 1 };
            for (i, path) in f.covers.iter().enumerate() {
                if let Some(Some(pic)) = self.covers.get(path) {
                    let (w, h) = (r.w / side as f64, r.h / side as f64);
                    let (x, y) = (r.x + (i % side) as f64 * w, r.y + (i / side) as f64 * h);
                    items.push((Rect { x, y, w, h }, 1.0, Paint::Photo(pic)));
                }
            }
            let label = &self.labels[&(f.name.clone(), f.photos)];
            items.push((Rect { y: r.y + r.h + t, h: l.line, ..r }, 1.0, Paint::Photo(label)));
        }
        if let Some(t) = &self.header {
            items.push((Rect { x: 0.0, y: (l.gap / 2.0).round(), w: screen.0, h: l.line }, 1.0, Paint::Photo(t)));
        }
        gpu.draw(view, screen, &items);
        drop(items);

        let paths: Vec<PathBuf> = visible.iter().flat_map(|f| f.covers.iter().cloned()).collect();
        self.request(&paths);
        if self.covers.len() > KEEP + paths.len() {
            self.covers.retain(|p, _| paths.contains(p));
        }
        if self.labels.len() > KEEP + visible.len() {
            self.labels.retain(|(name, n), _| visible.iter().any(|f| f.name == *name && f.photos == *n));
        }
        more
    }

    /// Nothing visible is still being prepared.
    pub fn ready(&self) -> bool {
        let q = self.shared.0.lock().unwrap();
        q.jobs.is_empty() && q.busy.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_fill_the_width_and_go_down() {
        for (w, h, scale, cols) in
            [(3840.0, 2160.0, 1.5, 9), (1876.0, 1006.0, 1.5, 4), (900.0, 1400.0, 1.5, 2), (200.0, 100.0, 2.0, 1)]
        {
            let l = Layout::new((w, h), scale);
            assert_eq!(l.cols, cols, "{w}x{h}: {l:?}");
            let r = l.cover(cols - 1);
            assert!(r.x + r.w <= w && r.x + r.w > w - l.gap - cols as f64 - 1.0, "{w}x{h}: {l:?}");
            let r = l.cover(cols * l.rows - 1);
            assert!(l.rows == 1 || r.y + r.h + l.line <= h, "{w}x{h}: {l:?}");
        }
    }

    /// Draws the browser into memory once all the covers are there. None if the machine has no GPU.
    fn shot(p: &mut Browser, cache: &Path, (w, h): (u32, u32), scale: f64) -> Option<(image::RgbaImage, Tiles)> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).ok()?;
        let mut gpu = Gpu::new(&adapter, wgpu::TextureFormat::Rgba8UnormSrgb);
        let font = Font::system().ok()?;
        let size = wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 };
        let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let screen = (w as f64, h as f64);
        let mut t = Tiles::new(cache, screen, scale, Arc::new(|| ()));
        let start = std::time::Instant::now();
        loop {
            let new = p.poll();
            t.update(screen, scale);
            let more = t.render(&mut gpu, &target.create_view(&Default::default()), screen, &font, p);
            let counted = (0..p.len()).all(|k| p.folder(k).photos.is_some());
            if !new && !more && counted && t.ready() {
                break;
            }
            assert!(start.elapsed().as_secs() < 30);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let stride = (w * 4).next_multiple_of(256);
        let buf = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (stride * h) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = gpu.device.create_command_encoder(&Default::default());
        let layout = wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(stride), rows_per_image: None };
        enc.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo { buffer: &buf, layout },
            size,
        );
        gpu.queue.submit([enc.finish()]);
        buf.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
        gpu.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let data = buf.slice(..).get_mapped_range().unwrap().to_vec();
        let rows = data.chunks_exact(stride as usize).flat_map(|r| &r[..w as usize * 4]).copied().collect();
        Some((image::RgbaImage::from_raw(w, h, rows)?, t))
    }

    #[test]
    fn covers_and_the_frame_are_drawn_where_clicks_expect_them() {
        let d = std::env::temp_dir().join(format!("riv-tiles-{}", std::process::id()));
        let (red, green) = ([200, 0, 0], [0, 200, 0]);
        for (f, c) in [("a", red), ("b", green)] {
            std::fs::create_dir_all(d.join("p").join(f)).unwrap();
            image::RgbImage::from_pixel(90, 60, image::Rgb(c)).save(d.join("p").join(f).join("1.png")).unwrap();
        }
        let mut p = Browser::new(crate::browser::Place::above(&d.join("p/a")), Arc::new(|| ()));
        p.mark();
        let shot = shot(&mut p, &d, (1000, 700), 1.0);
        std::fs::remove_dir_all(d).unwrap();
        let Some((img, t)) = shot else { return };
        assert_eq!(t.cols(), 3);
        for (k, c) in [(0, red), (1, green)] {
            let (x, y) = t.layout.cover(k).center();
            assert_eq!(img.get_pixel(x as u32, y as u32).0[..3], c, "the cover of folder {k}");
            assert_eq!(t.hit((x, y), 2), Some(k));
        }
        let (from, to, _) = t.links[t.links.len() - 2];
        assert_eq!(t.link(((from + to) / 2.0, t.layout.gap)), p.dir.parent().map(Path::to_path_buf));
        assert_eq!(t.link(t.layout.cover(0).center()), None);
        let y = t.layout.gap as u32 / 2 + 2;
        assert_eq!(img.get_pixel(t.layout.gap as u32 - 2, y).0[..3], MARK, "the selected path");
        assert_eq!(img.get_pixel(990, y).0[..3], BACK);
        let empty = t.layout.cover(2).center();
        assert_eq!(t.hit(empty, 2), None);
        let r = t.layout.cover(0);
        let (x, y) = r.center();
        for (x, y) in [(r.x - 2.0, y), (r.x + r.w + 1.0, y), (x, r.y - 2.0), (x, r.y + r.h + 1.0)] {
            assert_eq!(img.get_pixel(x as u32, y as u32).0[..3], [130, 180, 255], "the frame at {x} {y}");
        }
    }
}
