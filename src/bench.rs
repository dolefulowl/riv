//! Windowless run: the same Viewer renders into memory following a script.

use crate::gpu::Gpu;
use crate::loader::Photo;
use crate::viewer::Viewer;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const W: u32 = 3840;
const H: u32 = 2160;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

struct Bench {
    v: Viewer,
    target: wgpu::Texture,
    times: Vec<f64>,
    /// The slowest frame by stage: logic and uploads, commands, waiting for the GPU.
    worst: [f64; 4],
}

impl Bench {
    fn frame(&mut self) {
        let t = Instant::now();
        self.v.update(1.0 / 60.0);
        let a = t.elapsed();
        self.v.render(&self.target.create_view(&Default::default()));
        let b = t.elapsed();
        self.wait();
        let el = t.elapsed();
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        if ms(el) > self.worst[0] {
            self.worst = [ms(el), ms(a), ms(b - a), ms(el - b)];
        }
        self.times.push(el.as_secs_f64() * 1e3);
        std::thread::sleep(Duration::from_secs_f64(1.0 / 60.0).saturating_sub(el));
    }

    /// The photo is centered; at both ends of the ribbon the outer margin is at most one gap.
    fn placed(&self, i: usize) -> bool {
        let (r, n) = (self.v.photo_rect(i), self.v.photos.len());
        let (left, right) = (r.x, W as f64 - r.x - r.w);
        let gap = crate::layout::GAP / self.v.cam.upp;
        let middle = (left + right) / 2.0;
        let (first, last) = (i == 0, i + 1 == n);
        let want = match (first, last) {
            (true, false) => middle.min(gap),
            (false, true) => 2.0 * middle - middle.min(gap),
            _ => middle,
        };
        (left - want).abs() < 1.0 && (r.y + r.h / 2.0 - H as f64 / 2.0).abs() < 1.0
    }

    /// A step across a row edge: the frame does not change on key press, the way is one normal step.
    fn seamless(&mut self, dx: i32, out: &Path) {
        self.settle("row edge");
        (0..30).for_each(|_| self.frame());
        let a = self.shot(&out.join("wrap-a.png"));
        self.v.step(dx, 0);
        self.v.render(&self.target.create_view(&Default::default()));
        let b = self.shot(&out.join("wrap-b.png"));
        let bad = a.pixels().zip(b.pixels()).filter(|(a, b)| (0..3).any(|c| a[c].abs_diff(b[c]) > 24)).count();
        let share = bad as f64 / (W * H) as f64 * 100.0;
        let way = (self.v.cam.x - self.v.target.x).abs();
        println!("seam {dx:+}: {share:.3}% of pixels changed, distance {way:.2} cells");
        assert!(share < 1.0 && way < 1.5 && (self.v.cam.y - self.v.target.y).abs() < 0.2, "the seam is visible");
        (0..4).for_each(|_| self.frame());
        self.shot(&out.join(format!("wrap-mid{dx:+}.png")));
        self.settle("new row");
    }

    fn wait(&self) {
        self.v.gpu.device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    }

    fn report(&mut self, name: &str) {
        let mut t = std::mem::take(&mut self.times);
        t.sort_by(f64::total_cmp);
        let q = |k: f64| t[((t.len() - 1) as f64 * k) as usize];
        println!(
            "{name:<28} frames {:>4}  median {:>5.2} ms  99% {:>5.2} ms  max {:>5.2} ms  VRAM {:>4} MB | worst: logic {:.1} commands {:.1} GPU {:.1}",
            t.len(), q(0.5), q(0.99), q(1.0), self.v.vram >> 20,
            self.worst[1], self.worst[2], self.worst[3]
        );
        self.worst = [0.0; 4];
    }

    /// Runs frames until everything visible is sharp.
    fn settle(&mut self, name: &str) {
        let t = Instant::now();
        loop {
            self.frame();
            if self.v.sharp() {
                break;
            }
            assert!(t.elapsed().as_secs() < 120, "not sharp after 120 s");
        }
        println!("{name}: sharp after {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
    }

    fn shot(&self, path: &Path) -> image::RgbaImage {
        let buf = self.v.gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (W * H * 4) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut enc = self.v.gpu.device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(
            self.target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buf,
                layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(W * 4), rows_per_image: None },
            },
            self.target.size(),
        );
        self.v.gpu.queue.submit([enc.finish()]);
        buf.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
        self.wait();
        let data = buf.slice(..).get_mapped_range().unwrap().to_vec();
        let img = image::RgbaImage::from_raw(W, H, data).unwrap();
        img.save(path).unwrap();
        img
    }
}

pub fn run(photos: Vec<Photo>, cache: PathBuf, threads: usize, out: &Path) {
    std::fs::create_dir_all(out).unwrap();
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .expect("no GPU found");
    println!("GPU: {}, frame {W}x{H}, threads {threads}", adapter.get_info().name);
    let gpu = Gpu::new(&adapter, FORMAT);
    let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d { width: W, height: H, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let v = Viewer::new(photos, gpu, cache, threads, (W as f64, H as f64), Arc::new(|| ()));
    let mut b = Bench { v, target, times: Vec::new(), worst: [0.0; 4] };

    b.settle("start");
    b.report("first opening");
    b.shot(&out.join("1-grid.png"));

    // The folder browser one level above the photos, at a common scale of a 4K monitor.
    let dir = std::path::absolute(&b.v.photos[0].path).unwrap();
    let mut p = crate::browser::Browser::new(crate::browser::Place::above(dir.parent().unwrap()), Arc::new(|| ()));
    let font = crate::text::Font::system().expect("no font");
    let size = (W as f64, H as f64);
    let mut tiles = crate::tiles::Tiles::new(&b.v.cache, size, 1.5, Arc::new(|| ()));
    let (t, view) = (Instant::now(), b.target.create_view(&Default::default()));
    let mut worst = 0f64;
    loop {
        p.poll();
        tiles.update(size, 1.5);
        let f = Instant::now();
        let more = tiles.render(&mut b.v.gpu, &view, size, &font, &p);
        worst = worst.max(f.elapsed().as_secs_f64() * 1e3);
        b.wait();
        if !more && tiles.ready() && t.elapsed().as_secs_f64() > 0.5 {
            break;
        }
        assert!(t.elapsed().as_secs() < 30, "the covers are not ready after 30 s");
        std::thread::sleep(Duration::from_millis(16));
    }
    println!("folder browser: worst frame {worst:.1} ms");
    b.shot(&out.join("6-browser.png"));
    drop((tiles, p));

    // Wheel zoom into the first photo and back while full quality is loading.
    let r = b.v.photo_rect(0);
    b.v.cursor(r.x + r.w * 0.4, r.y + r.h * 0.4);
    for _ in 0..12 {
        b.v.wheel(1.0);
        (0..4).for_each(|_| b.frame());
    }
    b.settle("zoom into a photo");
    b.report("zoom");
    b.shot(&out.join("2-zoom.png"));

    // Panning while zoomed in: every new photo needs its original.
    for _ in 0..240 {
        b.v.drag(-60.0, -8.0);
        b.frame();
    }
    b.settle("after panning");
    b.report("panning up close");

    for _ in 0..16 {
        b.v.wheel(-1.0);
        (0..4).for_each(|_| b.frame());
    }
    b.settle("back to the grid");
    b.report("zoom out");

    // Double click on a visible photo: it must fill the screen, and a second one restores the view.
    let i = (0..b.v.photos.len())
        .find(|&i| {
            let r = b.v.photo_rect(i);
            r.x > 0.0 && r.y > H as f64 / 3.0 && r.x + r.w < W as f64 && r.y + r.h < H as f64
        })
        .unwrap();
    let (r, before) = (b.v.photo_rect(i), b.v.cam);
    b.v.cursor(r.x + r.w / 2.0, r.y + r.h / 2.0);
    b.v.double_click();
    b.settle("double click");
    // One second of looking, then a sudden move to the photo above.
    (0..60).for_each(|_| b.frame());
    let cols = (1..i).find(|k| (b.v.photo_rect(i - k).x - b.v.photo_rect(i).x).abs() < W as f64 / 2.0);
    let up = b.v.photo_rect(i - cols.unwrap());
    let here = b.v.photo_rect(i);
    b.v.drag(0.0, here.y - up.y);
    b.settle("adjacent photo");
    b.v.drag(0.0, up.y - here.y);
    b.settle("and back");
    let f = b.v.photo_rect(i);
    assert!((f.w - W as f64).abs() < 1.0 || (f.h - H as f64).abs() < 1.0, "the photo does not fill the screen");
    b.shot(&out.join("3-focus.png"));
    b.v.double_click();
    b.settle("double click back");
    assert!(b.v.cam.distance_px(&before, b.v.screen) < 0.5, "the view was not restored");
    b.report("double click");
    // Arrows: in the grid they only move the frame while it is on the screen, same as a double click when a photo is open.
    let grid_view = b.v.target;
    b.v.step(1, 0);
    assert!(b.v.target == grid_view, "an arrow key moved the grid");
    b.frame();
    b.shot(&out.join("7-frame.png"));
    let r = b.v.photo_rect(i);
    b.v.cursor(r.x + r.w / 2.0, r.y + r.h / 2.0);
    b.v.double_click();
    b.settle("open a photo");
    (0..60).for_each(|_| b.frame());
    let cols = b.v.cols() as i64;
    let mut at = i as i64;
    for (name, dx, dy) in [("right", 1, 0), ("up", 0, -1), ("left", -1, 0), ("down", 0, 1)] {
        b.v.step(dx, dy);
        b.settle(&format!("arrow {name}"));
        at += dx as i64 + dy as i64 * cols;
        let r = b.v.photo_rect(at as usize);
        let full = (r.w - W as f64).abs() < 1.0 || (r.h - H as f64).abs() < 1.0;
        assert!(full && b.placed(at as usize), "arrow {name}: wrong photo or wrong place");
        (0..60).for_each(|_| b.frame());
    }
    // Ends: there is nowhere to go past the first and the last photo.
    (0..500).for_each(|_| b.v.step(0, -1));
    (0..500).for_each(|_| b.v.step(-1, 0));
    b.settle("to the first photo");
    assert!(b.placed(0), "not the first photo");
    // All photos in turn: order, place on the screen, row edges.
    for k in 0..b.v.photos.len() {
        b.v.cam = b.v.target;
        assert!(b.placed(k), "photo {k} is out of place");
        if k + 1 == cols as usize || k == cols as usize || k == 3 {
            b.settle(&format!("photo {k}"));
            b.shot(&out.join(format!("edge-{k}.png")));
        }
        b.v.step(1, 0);
    }
    // The ribbon across a row edge both ways; vertical moves use the normal animation.
    while !b.placed(cols as usize - 1) {
        b.v.step(-1, 0);
        b.v.cam = b.v.target;
    }
    b.seamless(1, out);
    assert!(b.placed(cols as usize), "not the first photo of the next row");
    b.seamless(-1, out);
    assert!(b.placed(cols as usize - 1), "not the last photo of the previous row");
    (0..500).for_each(|_| b.v.step(-1, 0));
    b.settle("first again");
    b.v.double_click();
    b.settle("back to the grid");
    let r = b.v.photo_rect(0);
    assert!(r.x >= -1.0 && r.y >= -1.0 && r.w < W as f64 / 2.0, "the first photo is not visible in the grid");
    b.report("arrows");
    b.v.columns(-2);
    b.settle("2 columns fewer");
    b.report("columns");
    b.shot(&out.join("4-columns.png"));

    // At 1:1 scale the frame must match the original pixel for pixel.
    b.v.one_to_one(0);
    b.settle("1:1 scale");
    let got = b.shot(&out.join("5-native.png"));
    let orig = image::open(&b.v.photos[0].path).unwrap().into_rgba8();
    let (w, h) = (W.min(orig.width()), H.min(orig.height()));
    let mut worst = 0;
    for y in 0..h {
        for x in 0..w {
            let (a, o) = (got.get_pixel(x, y).0, orig.get_pixel(x, y).0);
            worst = (0..3).map(|c| a[c].abs_diff(o[c])).max().unwrap().max(worst);
        }
    }
    println!("1:1 against the original: worst difference {worst} of 255 over {w}x{h}");

    let t = Instant::now();
    while !b.v.idle() && t.elapsed().as_secs() < 120 {
        b.frame();
    }
    b.report("remaining thumbnails");
    println!("peak VRAM for pictures: {} MB", b.v.peak_vram >> 20);
    drop((got, orig));
    // A click on a photo in the file manager: it is open, with its whole folder around.
    let path = std::path::absolute(&b.v.photos[7].path).unwrap();
    let (photos, start) = crate::loader::scan_open(std::slice::from_ref(&path));
    assert!(photos[start.unwrap()].path == path && photos.len() == b.v.photos.len());
    b.v.replace(photos, start);
    b.settle("open from the file manager");
    assert!(b.placed(7), "the wrong photo is open");
    b.v.resize(W, H - 400);
    let r = b.v.photo_rect(7);
    assert!((r.h - (H - 400) as f64).abs() < 1.0, "the photo was not refitted to the window");
    b.v.resize(W, H);
    b.v.step(1, 0);
    b.settle("arrow");
    assert!(b.placed(8));
    b.v.double_click();
    b.settle("to the grid");
    assert!(b.v.photo_rect(8).w < W as f64 / 2.0);
    memory("right away");
    (0..150).for_each(|_| b.frame());
    memory("after 2.5 s idle");
}

fn memory(name: &str) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mb = |k: &str| {
        let l = status.lines().find(|l| l.starts_with(k)).unwrap_or("");
        l.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) / 1024
    };
    println!("memory {name}: {} MB (own data {}), peak {}", mb("VmRSS"), mb("RssAnon"), mb("VmHWM"));
}
