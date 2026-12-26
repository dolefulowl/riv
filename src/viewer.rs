//! Viewing state: camera, choice of quality, memory. Knows nothing about the window.

use crate::gpu::{Gpu, Paint, Texture, Upload};
use crate::layout::{Camera, GAP, Grid, Rect};
use crate::loader::{FIT, Job, LEVELS, Loader, Mip, Photo, Rank};
use std::path::PathBuf;
use std::sync::Arc;

/// How much to send to the GPU per frame.
/// Little while moving, to avoid stutter; more at rest.
const UPLOAD_MOVING: usize = 4 << 20;
const UPLOAD_STILL: usize = 16 << 20;
/// How much video memory the pictures may take.
const VRAM_BUDGET: u64 = 1536 << 20;
/// How many neighboring photos to prepare ahead when viewing up close.
const AHEAD: usize = 6;
/// The same for an open photo, as steps (in the last direction, across it), the most likely first.
const AHEAD_OPEN: [(i64, i64); 7] = [(1, 0), (2, 0), (-1, 0), (3, 0), (4, 0), (0, 1), (0, -1)];
const AHEAD_LIGHT: [(i64, i64); 10] =
    [(2, 0), (3, 0), (4, 0), (5, 0), (6, 0), (7, 0), (8, 0), (-1, 0), (-2, 0), (-3, 0)];
/// The level of a light copy: 1024, it is in the disk cache.
const LIGHT: usize = 2;
/// Camera animation speed, 1/s.
const EASE: f64 = 18.0;

struct Slot {
    tex: [Option<Texture>; LEVELS],
    used: [u64; LEVELS],
    /// The long side of tex[FIT]: after a window resize it is outdated, but still good enough to show.
    fit: u32,
    failed: bool,
}

pub struct Viewer {
    pub photos: Arc<Vec<Photo>>,
    pub gpu: Gpu,
    loader: Loader,
    cache: PathBuf,
    threads: usize,
    wake: Arc<dyn Fn() + Send + Sync>,
    slots: Vec<Slot>,
    upload: Option<(usize, usize, u32, Upload)>,
    grid: Grid,
    pub screen: (f64, f64),
    pub cam: Camera,
    pub target: Camera,
    /// The view before the double click, to return to.
    before_focus: Option<Camera>,
    /// The photo that filled the screen before the 1:1 view, to return to.
    before_actual: Option<usize>,
    /// The open photo and the view it was opened in.
    focused: Option<(usize, Camera)>,
    /// The last arrow step as an index difference: photos further that way are prepared first.
    heading: i64,
    /// How visible the ribbon is: rows continue each other while a photo is open.
    ribbon: f64,
    /// The number of columns was chosen by hand.
    own_cols: bool,
    cursor: (f64, f64),
    /// What the current view needs, according to the last plan().
    wanted: Vec<[bool; LEVELS]>,
    dirty: bool,
    frame: u64,
    pub vram: u64,
    pub peak_vram: u64,
    /// Drawn over the photos, in screen pixels.
    pub overlay: Option<(Rect, Texture)>,
}

fn empty_slots(n: usize) -> Vec<Slot> {
    let slot = || Slot { tex: Default::default(), used: Default::default(), fit: 0, failed: false };
    std::iter::repeat_with(slot).take(n).collect()
}

impl Viewer {
    pub fn new(
        photos: Vec<Photo>,
        gpu: Gpu,
        cache: PathBuf,
        threads: usize,
        screen: (f64, f64),
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Viewer {
        let photos = Arc::new(photos);
        let loader = Loader::new(photos.clone(), cache.clone(), gpu.max_side, threads, wake.clone());
        let slots = empty_slots(photos.len());
        let zero = Camera { x: 0.0, y: 0.0, upp: 1.0 };
        let mut v = Viewer {
            grid: Grid::new(&[], 1),
            photos,
            gpu,
            loader,
            cache,
            threads,
            wake,
            slots,
            upload: None,
            screen,
            cam: zero,
            target: zero,
            before_focus: None,
            before_actual: None,
            focused: None,
            heading: 1,
            ribbon: 0.0,
            own_cols: false,
            cursor: (screen.0 / 2.0, screen.1 / 2.0),
            wanted: Vec::new(),
            dirty: true,
            frame: 0,
            vram: 0,
            peak_vram: 0,
            overlay: None,
        };
        v.reset_grid();
        v
    }

    /// Shows other photos in the same window.
    pub fn replace(&mut self, photos: Vec<Photo>, start: Option<usize>) {
        self.photos = Arc::new(photos);
        self.loader = Loader::new(
            self.photos.clone(),
            self.cache.clone(),
            self.gpu.max_side,
            self.threads,
            self.wake.clone(),
        );
        self.slots = empty_slots(self.photos.len());
        self.upload = None;
        self.wanted.clear();
        self.vram = 0;
        self.reset_grid();
        if let Some(i) = start {
            self.show(i);
        }
    }

    /// Opens a photo at once; a double click returns to the grid.
    pub fn show(&mut self, i: usize) {
        self.before_focus = Some(self.home(self.grid.rects[i].center().1));
        self.focus(i);
        self.cam = self.target;
        self.ribbon = 1.0;
        self.dirty = true;
    }

    fn sizes(&self) -> Vec<(u32, u32)> {
        self.photos.iter().map(|p| p.size).collect()
    }

    /// Initial view: the grid at screen width, starting from the first row.
    fn reset_grid(&mut self) {
        let s = self.sizes();
        self.grid = Grid::new(&s, Grid::best_cols(&s, self.screen, 240.0));
        self.own_cols = false;
        self.target = self.home(0.0);
        self.cam = self.target;
        self.before_focus = None;
        self.before_actual = None;
        self.focused = None;
        self.heading = 1;
        self.ribbon = 0.0;
        self.dirty = true;
    }

    /// The grid at screen width; y is the point to put in the center.
    fn home(&self, y: f64) -> Camera {
        let whole = Rect { x: 0.0, y: 0.0, w: self.grid.w, h: self.grid.h };
        let mut c = Camera::fit(&whole, self.screen, 1.03);
        c.upp = c.upp.min(self.grid.w * 1.03 / self.screen.0);
        let (lo, hi) = self.ends(self.grid.h, self.screen.1, c.upp);
        c.y = if lo >= hi { self.grid.h / 2.0 } else { y.clamp(lo, hi) };
        c
    }

    /// Camera positions along one axis at which the grid touches the screen edges.
    fn ends(&self, size: f64, screen: f64, upp: f64) -> (f64, f64) {
        let half = screen / 2.0 * upp;
        let pad = self.grid.w * 0.015;
        (half - pad, size - half + pad)
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        let new = (w.max(1) as f64, h.max(1) as f64);
        if new == self.screen {
            return;
        }
        // Until the user touches anything, the grid adapts to the window.
        let untouched = self.target == self.home(0.0);
        let open = self.focused.filter(|_| self.is_focused());
        self.screen = new;
        if let Some((i, _)) = open {
            // An open photo stays open and is refitted to the new size.
            if !self.own_cols {
                self.reset_grid();
            }
            self.show(i);
        } else if untouched && self.own_cols {
            self.target = self.home(0.0);
            self.cam = self.target;
        } else if untouched {
            self.reset_grid();
        }
        self.dirty = true;
    }

    pub fn cursor(&mut self, x: f64, y: f64) {
        self.cursor = (x, y);
    }

    pub fn wheel(&mut self, steps: f64) {
        // Horizontal scrolling arrives as a zero vertical step.
        if steps == 0.0 {
            return;
        }
        let min = self.min_upp();
        let max = (self.grid.w / self.screen.0).max(self.grid.h / self.screen.1) * 1.5;
        let upp = (self.target.upp * 1.25f64.powf(-steps)).clamp(min, max.max(min));
        self.target.zoom_at(self.cursor, self.screen, upp);
        self.before_focus = None;
        self.before_actual = None;
        self.moved();
        if steps < 0.0 {
            // When zooming out, the grid returns to the center instead of staying at the side.
            let axis = |c: f64, size: f64, screen: f64| {
                let (half, pad) = (screen / 2.0 * upp, screen * 0.05 * upp);
                let (lo, hi) = (half - pad, size - half + pad);
                if lo >= hi { size / 2.0 } else { c.clamp(lo, hi) }
            };
            self.target.x = axis(self.target.x, self.grid.w, self.screen.0);
            self.target.y = axis(self.target.y, self.grid.h, self.screen.1);
        }
    }

    /// Zoom limit: 8 screen pixels per pixel of the largest photo.
    fn min_upp(&self) -> f64 {
        let f = |(r, p): (&Rect, &Photo)| r.w / p.size.0 as f64;
        self.grid.rects.iter().zip(self.photos.iter()).map(f).fold(1.0, f64::min) / 8.0
    }

    pub fn drag(&mut self, dx: f64, dy: f64) {
        self.target.x -= dx * self.target.upp;
        self.target.y -= dy * self.target.upp;
        self.moved();
        // Dragging follows the hand directly, without smoothing.
        self.cam.x = self.target.x;
        self.cam.y = self.target.y;
    }

    pub fn double_click(&mut self) {
        self.before_actual = None;
        if let Some(mut c) = self.before_focus.take() {
            // After arrow keys the photo may be outside the old view: move the view to it.
            if let Some(i) = self.current() {
                let r = c.to_screen(&self.grid.rects[i], self.screen);
                let shift = |a: f64, size: f64, screen: f64| {
                    if a < 0.0 { a } else { (a + size - screen).max(0.0).min(a) }
                };
                c.x += shift(r.x, r.w, self.screen.0) * c.upp;
                c.y += shift(r.y, r.h, self.screen.1) * c.upp;
            }
            self.target = c;
        } else {
            let w = self.cam.to_world(self.cursor, self.screen);
            if let Some(i) = self.grid.hit(w.0, w.1) {
                self.before_focus = Some(self.target);
                self.focus(i);
            }
        }
        self.dirty = true;
    }

    /// Shows a photo at 1:1, one photo pixel per screen pixel: the open one, or the one under the cursor.
    pub fn actual_size(&mut self) {
        let w = self.target.to_world(self.cursor, self.screen);
        let open = self.focused.filter(|_| self.is_focused()).map(|(i, _)| i);
        let Some(i) = open.or_else(|| self.grid.hit(w.0, w.1)).or_else(|| self.nearest()) else { return };
        let r = self.grid.rects[i];
        let upp = r.w / self.photos[i].size.0 as f64;
        if (self.target.upp / upp - 1.0).abs() < 1e-9 {
            return;
        }
        self.before_focus.get_or_insert(self.target);
        self.before_actual = open;
        // The point under the cursor stays there, but no space is wasted beyond the photo.
        self.target.zoom_at(self.cursor, self.screen, upp);
        let axis = |c: f64, start: f64, size: f64, screen: f64| {
            let half = screen / 2.0 * upp;
            if size <= half * 2.0 { start + size / 2.0 } else { c.clamp(start + half, start + size - half) }
        };
        self.target.x = axis(self.target.x, r.x, r.w, self.screen.0);
        self.target.y = axis(self.target.y, r.y, r.h, self.screen.1);
        self.dirty = true;
    }

    /// One step back: from 1:1 to the photo that filled the screen, from a photo to the grid.
    pub fn back(&mut self) {
        if let Some(i) = self.before_actual {
            self.focus(i);
        } else if self.before_focus.is_some() {
            self.double_click();
        } else {
            // After the wheel there is no view to return to.
            let home = self.home(self.target.y);
            if self.target.upp < home.upp * 0.999 {
                self.target = home;
            }
        }
        self.dirty = true;
    }

    /// The photo nearest to the screen center.
    fn nearest(&self) -> Option<usize> {
        let dist = |i: usize| {
            let c = self.grid.rects[i].center();
            (c.0 - self.target.x).hypot(c.1 - self.target.y)
        };
        (0..self.grid.rects.len()).min_by(|&a, &b| dist(a).total_cmp(&dist(b)))
    }

    /// The open photo, or the one nearest to the center if the view has moved since.
    pub fn current(&self) -> Option<usize> {
        match self.focused {
            Some((i, c)) if c == self.target => Some(i),
            _ => self.nearest(),
        }
    }

    fn is_focused(&self) -> bool {
        self.focused.is_some_and(|(_, c)| c == self.target)
    }

    /// Offsets at which the grid is drawn: itself and its continuations on both sides.
    fn copies(&self, cam: &Camera, ribbon: bool) -> Vec<(f64, f64)> {
        let mut v = vec![(0.0, 0.0)];
        if ribbon {
            let (px, py) = self.grid.wrap;
            let near = ((cam.x - self.grid.w / 2.0) / px).round() as i64;
            let side = (self.screen.0 / 2.0 * cam.upp / px).ceil() as i64;
            let all = near - side..=near + side;
            v.extend(all.filter(|&k| k != 0).map(|k| (k as f64 * px, k as f64 * py)));
        }
        v
    }

    fn place(&self, i: usize, cam: &Camera, copy: (f64, f64)) -> Rect {
        let r = self.grid.rects[i];
        cam.to_screen(&Rect { x: r.x + copy.0, y: r.y + copy.1, ..r }, self.screen)
    }

    /// Fits a photo to the screen. At both ends of the ribbon the outer margin is at most one gap.
    fn focus(&mut self, i: usize) {
        let r = self.grid.rects[i];
        let mut c = Camera::fit(&r, self.screen, 1.0);
        let half = self.screen.0 / 2.0 * c.upp;
        let (first, last) = (i == 0, i + 1 == self.photos.len());
        // A single photo stays in the center.
        if first && !last {
            c.x = c.x.max(r.x - GAP + half);
        } else if last && !first {
            c.x = c.x.min(r.x + r.w + GAP - half);
        }
        self.target = c;
        self.before_actual = None;
        self.focused = Some((i, c));
    }

    /// Arrows in the grid: the view moves by a row or a column and lines up with it.
    fn scroll(&mut self, dx: i32, dy: i32) {
        let (t, g) = (self.target, &self.grid);
        let x = self.shifted(t.x, dx, g.w, self.screen.0, 1.0 + GAP);
        let y = self.shifted(t.y, dy, g.h, self.screen.1, -g.wrap.1);
        self.target = Camera { x, y, ..t };
        self.dirty = true;
    }

    /// One axis of scroll(): the new camera position after a step of one cell.
    fn shifted(&self, at: f64, step: i32, size: f64, screen: f64, cell: f64) -> f64 {
        let (lo, hi) = self.ends(size, screen, self.target.upp);
        // Nothing to scroll when everything fits; the margin absorbs rounding.
        if step == 0 || hi - lo < 1e-6 {
            return at;
        }
        let n = (at - lo) / cell;
        let to = |n: f64| (lo + n * cell).clamp(lo, hi);
        // A cell that is almost lined up already does not count as a step.
        if step > 0 { to((n + 0.3).floor() + 1.0).max(at) } else { to((n - 0.3).ceil() - 1.0).min(at) }
    }

    /// Arrow keys. Up close the neighboring photo fills the screen, in the grid the view scrolls.
    pub fn step(&mut self, dx: i32, dy: i32) {
        let Some(i) = self.current() else { return };
        let r = self.target.to_screen(&self.grid.rects[i], self.screen);
        if r.w < self.screen.0 * 0.5 && r.h < self.screen.1 * 0.5 {
            return self.scroll(dx, dy);
        }
        let by = dx as i64 + dy as i64 * self.grid.cols as i64;
        let next = i as i64 + by;
        if next < 0 || next >= self.photos.len() as i64 {
            return;
        }
        if self.before_focus.is_none() {
            self.before_focus = Some(self.home(self.target.y));
        }
        self.focus(next as usize);
        self.heading = by;
        // Moving to another row: the camera jumps to the same place in the adjacent copy.
        // The picture does not change, and the new photo is one normal step away.
        let rows = (next as usize / self.grid.cols) as f64 - (i / self.grid.cols) as f64;
        if dx != 0 && rows != 0.0 {
            self.cam.x -= rows * self.grid.wrap.0;
            self.cam.y -= rows * self.grid.wrap.1;
            self.ribbon = 1.0;
        }
        self.dirty = true;
    }

    pub fn cols(&self) -> usize {
        self.grid.cols
    }

    /// Changes the number of columns, keeping the same photo in view.
    pub fn columns(&mut self, delta: i32) {
        let near = self.nearest();
        let cols = (self.grid.cols as i32 + delta).max(1) as usize;
        self.grid = Grid::new(&self.sizes(), cols);
        self.own_cols = true;
        self.target = self.home(near.map_or(0.0, |i| self.grid.rects[i].center().1));
        self.cam = self.target;
        self.before_focus = None;
        self.before_actual = None;
        self.focused = None;
        self.heading = 1;
        self.ribbon = 0.0;
        self.dirty = true;
    }

    fn moved(&mut self) {
        self.target.x = self.target.x.clamp(0.0, self.grid.w);
        self.target.y = self.target.y.clamp(0.0, self.grid.h);
        self.dirty = true;
    }

    /// Prepares a frame. true means another frame is needed right after this one.
    pub fn update(&mut self, dt: f64) -> bool {
        self.frame += 1;
        let k = 1.0 - (-EASE * dt).exp();
        self.cam = self.cam.lerp(&self.target, k);
        let ribbon = if self.is_focused() { 1.0 } else { 0.0 };
        self.ribbon += (ribbon - self.ribbon) * k;
        let fading = (self.ribbon - ribbon).abs() > 0.01;
        if !fading {
            self.ribbon = ribbon;
        }
        let moving = self.cam.distance_px(&self.target, self.screen) > 0.3;
        if !moving {
            self.cam = self.target;
        }
        if self.dirty {
            self.dirty = false;
            self.plan();
        }
        let uploading = self.pump(if moving { UPLOAD_MOVING } else { UPLOAD_STILL });
        // A new texture changes the plan: what else to load and what to evict.
        if self.dirty {
            self.dirty = false;
            self.plan();
        }
        moving || uploading || fading
    }

    /// Takes finished pictures and sends them to the GPU bit by bit.
    fn pump(&mut self, mut budget: usize) -> bool {
        loop {
            if let Some((p, l, side, _)) = self.upload
                && self.stale(p, l, side)
            {
                let (_, _, _, u) = self.upload.take().unwrap();
                drop(u.finish());
                self.loader.done(p, l);
                self.dirty = true;
            }
            if let Some((_, _, _, u)) = &mut self.upload {
                if !self.gpu.step(u, &mut budget) {
                    return true;
                }
                let (p, l, side, u) = self.upload.take().unwrap();
                self.loader.done(p, l);
                let u = u.finish();
                self.vram += u.bytes;
                self.peak_vram = self.peak_vram.max(self.vram);
                if let Some(old) = self.slots[p].tex[l].replace(u) {
                    self.vram -= old.bytes;
                }
                self.slots[p].used[l] = self.frame;
                if l == FIT {
                    self.slots[p].fit = side;
                }
                self.dirty = true;
            }
            let Ok(r) = self.loader.rx.try_recv() else { return false };
            if self.stale(r.photo, r.level, r.side) {
                std::thread::spawn(move || drop(r.mips));
                self.loader.done(r.photo, r.level);
                self.dirty = true;
                continue;
            }
            match r.mips {
                Ok(m) => self.upload = Some((r.photo, r.level, r.side, self.gpu.upload(m))),
                Err(e) => {
                    eprintln!("{}: {e}", self.photos[r.photo].path.display());
                    self.slots[r.photo].failed = true;
                    self.loader.done(r.photo, r.level);
                    self.dirty = true;
                }
            }
        }
    }

    /// A large picture that is no longer needed would only delay the needed ones.
    fn stale(&self, photo: usize, level: usize, side: u32) -> bool {
        level > LIGHT && !self.wanted[photo][level] || side != self.photos[photo].side(level, self.screen)
    }

    /// The level is on the GPU in its current size.
    fn has(&self, i: usize, level: usize) -> bool {
        let s = &self.slots[i];
        s.tex[level].is_some() && (level != FIT || s.fit == self.photos[i].side(FIT, self.screen))
    }

    fn need(&self, i: usize, cam: &Camera) -> usize {
        let r = &self.grid.rects[i];
        // A small tolerance: the eye does not notice 5%, but it saves memory.
        self.photos[i].level_for(r.w.max(r.h) / cam.upp / 1.05, self.screen)
    }

    /// Decides what to load (for the view the camera is flying to) and what to evict.
    fn plan(&mut self) {
        let cam = self.target;
        let (w, h) = self.screen;
        let view = Rect { x: 0.0, y: 0.0, w, h };
        let near = view.grow(w * 0.5, h);
        let mut visible = Vec::new();
        let mut around = Vec::new();
        let copies = self.copies(&cam, self.is_focused());
        let center = |s: &Rect| (s.center().0 - w / 2.0).hypot(s.center().1 - h / 2.0);
        for i in 0..self.photos.len() {
            // Of all copies of a photo, the one nearest to the screen center matters.
            let s = copies
                .iter()
                .map(|&c| self.place(i, &cam, c))
                .min_by(|a, b| {
                    let key = |s: &Rect| (!s.intersects(&view), center(s));
                    let (a, b) = (key(a), key(b));
                    a.0.cmp(&b.0).then(a.1.total_cmp(&b.1))
                })
                .unwrap();
            // The closer to the cursor, the earlier in the queue.
            let dx = (s.x - self.cursor.0).max(self.cursor.0 - s.x - s.w).max(0.0);
            let dy = (s.y - self.cursor.1).max(self.cursor.1 - s.y - s.h).max(0.0);
            if s.intersects(&view) {
                visible.push((dx.hypot(dy), i));
            } else if s.intersects(&near) {
                around.push((dx.hypot(dy), i, center(&s)));
            }
        }
        visible.sort_by(|a, b| a.0.total_cmp(&b.0));
        around.sort_by(|a, b| a.0.total_cmp(&b.0));

        let mut keep = vec![[false; LEVELS]; self.photos.len()];
        let mut jobs = Vec::new();
        for &(_, i) in &visible {
            keep[i][0] = true;
            if self.slots[i].tex.iter().all(Option::is_none) {
                jobs.push((i, 0));
            }
        }
        for &(_, i) in &visible {
            let l = self.need(i, &cam);
            keep[i][l] = true;
            jobs.push((i, l));
        }
        for &(_, i, _) in &around {
            keep[i][0] = true;
            jobs.push((i, 0));
        }
        // Viewing up close: neighbors beyond the screen edge are loaded in the same quality,
        // but so that some video memory stays free on top of the visible ones.
        let mut ahead = Vec::new();
        let open = self.focused.filter(|_| self.is_focused()).map(|(i, _)| i);
        if open.is_some() || visible.iter().any(|&(_, i)| self.need(i, &cam) > LIGHT) {
            let next: Vec<usize> = match open {
                Some(i) => self.neighbors(i, &AHEAD_OPEN),
                None => {
                    let mut v: Vec<(f64, usize)> = around.iter().map(|&(_, i, c)| (c, i)).collect();
                    v.sort_by(|a, b| a.0.total_cmp(&b.0));
                    v.into_iter().map(|(_, i)| i).take(AHEAD).collect()
                }
            };
            // Fast flipping outruns full quality, so a light copy of more photos comes right after the first one.
            let light = open.map_or(Vec::new(), |i| self.neighbors(i, &AHEAD_LIGHT));
            let full = |&i: &usize| (i, self.need(i, &cam));
            let light = light.iter().map(|&i| (i, self.need(i, &cam).min(LIGHT)));
            let order = next.iter().take(1).map(full).chain(light).chain(next.iter().skip(1).map(full));
            let mut sum: u64 = visible.iter().map(|&(_, i)| self.photos[i].bytes(self.need(i, &cam), self.screen)).sum();
            for (i, l) in order {
                if keep[i][l] {
                    continue;
                }
                sum += self.photos[i].bytes(l, self.screen);
                if sum > VRAM_BUDGET / 4 * 3 {
                    break;
                }
                keep[i][l] = true;
                ahead.push((i, l));
            }
        }
        self.evict(&keep);
        self.wanted = keep;
        let (photos, screen) = (self.photos.clone(), self.screen);
        let ranked = |rank| {
            let photos = &photos;
            move |(photo, level): (usize, usize)| Job { photo, level, side: photos[photo].side(level, screen), rank }
        };
        let mut jobs: Vec<Job> = jobs.into_iter().map(ranked(Rank::Now)).collect();
        jobs.extend(ahead.into_iter().map(ranked(Rank::Ahead)));
        // The remaining thumbnails are loaded in advance while there is room for them.
        if self.vram < VRAM_BUDGET / 2 {
            jobs.extend((0..self.photos.len()).map(|i| (i, 0)).map(ranked(Rank::Later)));
        }
        let mut seen = std::collections::HashSet::new();
        jobs.retain(|j| {
            !self.slots[j.photo].failed
                && !self.has(j.photo, j.level)
                && seen.insert((j.photo, j.level))
        });
        self.loader.request(jobs);
    }

    /// Photos around the open one: `ahead` counts steps in the last direction, `side` is the other axis.
    fn neighbors(&self, i: usize, steps: &[(i64, i64)]) -> Vec<usize> {
        let side = if self.heading.abs() == 1 { self.grid.cols as i64 } else { 1 };
        let at = |&(ahead, across): &(i64, i64)| i as i64 + ahead * self.heading + across * side;
        let all = 0..self.photos.len() as i64;
        steps.iter().map(at).filter(|k| all.contains(k)).map(|k| k as usize).collect()
    }

    fn evict(&mut self, keep: &[[bool; LEVELS]]) {
        if self.vram <= VRAM_BUDGET {
            return;
        }
        let mut old = Vec::new();
        for (i, s) in self.slots.iter().enumerate() {
            for l in 0..LEVELS {
                if s.tex[l].is_some() && !keep[i][l] {
                    // Large levels first, thumbnails last.
                    old.push((l == 0, s.used[l], i, l));
                }
            }
        }
        old.sort_unstable();
        for (_, _, i, l) in old {
            if self.vram <= VRAM_BUDGET {
                break;
            }
            self.vram -= self.slots[i].tex[l].take().unwrap().bytes;
        }
    }

    pub fn render(&mut self, view: &wgpu::TextureView) {
        let screen = self.screen;
        let area = Rect { x: 0.0, y: 0.0, w: screen.0, h: screen.1 };
        let mut items = Vec::new();
        // When opening from the grid, the ribbon appears only near the end of the zoom.
        let close = self.focused.map_or(0.0, |(_, c)| ((2.0 - self.cam.upp / c.upp) / 0.6).clamp(0.0, 1.0));
        let ghost = (self.ribbon * close) as f32;
        let copies = self.copies(&self.cam, ghost > 0.01);
        let all = (0..self.photos.len()).flat_map(|i| copies.iter().map(move |&c| (i, c)));
        for (i, copy) in all {
            let r = self.place(i, &self.cam, copy);
            if !r.intersects(&area) {
                continue;
            }
            let alpha = if copy == (0.0, 0.0) { 1.0 } else { ghost };
            let need = self.need(i, &self.cam);
            let s = &mut self.slots[i];
            // The right level, else the nearest better one, else the best of the worse ones.
            let best = (need..LEVELS)
                .find(|&l| s.tex[l].is_some())
                .or_else(|| (0..need).rev().find(|&l| s.tex[l].is_some()));
            if let Some(l) = best {
                s.used[l] = self.frame;
            }
            items.push((r, alpha, i, best));
        }
        let mut items: Vec<(Rect, f32, Paint)> = items
            .into_iter()
            .map(|(r, alpha, i, best)| {
                let s = &self.slots[i];
                let paint = match best {
                    Some(l) => Paint::Photo(s.tex[l].as_ref().unwrap()),
                    None if s.failed => Paint::Broken,
                    None => Paint::Loading,
                };
                (r, alpha, paint)
            })
            .collect();
        if let Some((r, t)) = &self.overlay {
            items.push((*r, 1.0, Paint::Photo(t)));
        }
        self.gpu.draw(view, screen, &items);
    }

    /// Puts a picture over the photos, in the bottom left corner.
    pub fn set_overlay(&mut self, m: Mip) {
        let (w, h) = (m.w as f64, m.h as f64);
        let mut u = self.gpu.upload(vec![m]);
        self.gpu.step(&mut u, &mut { usize::MAX });
        self.overlay = Some((Rect { x: 0.0, y: self.screen.1 - h, w, h }, u.finish()));
    }

    /// All visible photos are shown in the needed quality (or cannot be read).
    pub fn sharp(&self) -> bool {
        let area = Rect { x: 0.0, y: 0.0, w: self.screen.0, h: self.screen.1 };
        let copies = self.copies(&self.cam, self.is_focused());
        self.cam == self.target
            && (0..self.photos.len()).all(|i| {
                !copies.iter().any(|&c| self.place(i, &self.cam, c).intersects(&area))
                    || self.slots[i].failed
                    || self.has(i, self.need(i, &self.cam))
            })
    }

    pub fn idle(&self) -> bool {
        self.upload.is_none() && self.loader.idle()
    }

    pub fn photo_rect(&self, i: usize) -> Rect {
        self.cam.to_screen(&self.grid.rects[i], self.screen)
    }

    /// 1:1 scale with the top left corner of the photo in the corner of the screen.
    pub fn one_to_one(&mut self, i: usize) {
        let r = self.grid.rects[i];
        let upp = r.w / self.photos[i].size.0 as f64;
        self.target = Camera {
            x: r.x + self.screen.0 / 2.0 * upp,
            y: r.y + self.screen.1 / 2.0 * upp,
            upp,
        };
        self.cam = self.target;
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Twenty photos without a window. None if the machine has no GPU.
    fn viewer(name: &str) -> Option<Viewer> {
        let (v, d) = viewer_of(name, 30, 20)?;
        std::fs::remove_dir_all(d).unwrap();
        Some(v)
    }

    /// The same with photos of the given size, which can also be loaded until the folder is removed.
    fn viewer_of(name: &str, w: u32, h: u32) -> Option<(Viewer, PathBuf)> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).ok()?;
        let gpu = Gpu::new(&adapter, wgpu::TextureFormat::Rgba8UnormSrgb);
        let d = std::env::temp_dir().join(format!("riv-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        image::RgbImage::new(w, h).save(d.join("0.png")).unwrap();
        for i in 1..20 {
            std::fs::copy(d.join("0.png"), d.join(format!("{i}.png"))).unwrap();
        }
        let (photos, _) = crate::loader::scan(std::slice::from_ref(&d));
        Some((Viewer::new(photos, gpu, d.clone(), 1, (1920.0, 1080.0), Arc::new(|| ())), d))
    }

    #[test]
    fn chosen_columns_survive_a_resize() {
        let Some(mut v) = viewer("columns") else { return };
        v.columns(1);
        let chosen = v.cols();
        v.resize(1900, 1000);
        assert_eq!(v.cols(), chosen);
    }

    #[test]
    fn arrows_scroll_the_grid_by_rows() {
        let Some(mut v) = viewer("rows") else { return };
        let whole = v.target;
        v.step(0, 1);
        assert_eq!(v.target, whole, "all rows are on screen, nothing to scroll");

        while v.cols() > 3 {
            v.columns(-1);
        }
        (0..100).for_each(|_| v.step(0, -1));
        let top = v.target;
        let at = |v: &Viewer, i: usize| v.target.to_screen(&v.grid.rects[i], v.screen);
        let first = at(&v, 0);
        v.step(1, 0);
        v.step(-1, 0);
        assert_eq!(v.target, top, "all columns are on screen");
        v.step(0, 1);
        assert!((at(&v, 3).y - first.y).abs() < 1e-6, "the second row took the place of the first");
        assert_eq!((v.target.x, v.target.upp), (top.x, top.upp));

        // From a place between the rows the view lines up again.
        v.drag(0.0, -first.h * 0.5);
        v.step(0, 1);
        assert!((at(&v, 9).y - first.y).abs() < 1e-6 || (at(&v, 6).y - first.y).abs() < 1e-6);

        (0..100).for_each(|_| v.step(0, 1));
        let last = at(&v, 19);
        assert!(last.y + last.h <= v.screen.1 && last.y + last.h > v.screen.1 - first.h);
        (0..100).for_each(|_| v.step(0, -1));
        assert_eq!(v.target, top, "back at the very top");
    }

    #[test]
    fn arrows_scroll_a_zoomed_grid_by_columns() {
        let Some(mut v) = viewer("cols") else { return };
        let cols = v.cols();
        assert!(cols > 3);
        // Not with the wheel: it does not let such tiny photos grow.
        v.target.upp /= 1.5;
        let start = v.target;
        let at = |v: &Viewer, i: usize| v.target.to_screen(&v.grid.rects[i], v.screen);
        (0..100).for_each(|_| v.step(-1, 0));
        let first = at(&v, 0);
        assert!(first.x >= 0.0 && first.x < first.w);
        v.step(1, 0);
        assert!((at(&v, 1).x - first.x).abs() < 1e-6, "the second column took the place of the first");
        (0..100).for_each(|_| v.step(1, 0));
        let last = at(&v, cols - 1);
        assert!(last.x + last.w <= v.screen.0 && last.x + last.w > v.screen.0 - first.w);
        assert_eq!((v.target.y, v.target.upp), (start.y, start.upp));
    }

    #[test]
    fn next_photos_are_prepared_in_the_direction_of_flipping() {
        let Some((mut v, d)) = viewer_of("ahead", 4000, 2000) else { return };
        v.resize(3000, 1500);
        v.show(8);
        for (dx, open, next) in [(1, 9, [10, 11, 12]), (1, 10, [11, 12, 13]), (-1, 9, [8, 7, 6])] {
            v.step(dx, 0);
            v.update(0.0);
            assert_eq!(v.current(), Some(open));
            assert!(next.iter().all(|&i| v.wanted[i][FIT]), "photo {open}, step {dx}");
        }
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn an_open_photo_matches_the_screen_and_follows_a_resize() {
        let Some((mut v, d)) = viewer_of("fit", 4000, 2000) else { return };
        for (w, side) in [(3000, 3000), (2600, 2600), (5000, 4000)] {
            v.resize(w, w / 2);
            v.show(8);
            assert!(!v.has(8, FIT) && v.need(8, &v.target) == FIT);
            // The previous picture stays on screen until the new one is ready.
            assert_eq!(v.slots[8].tex[FIT].is_some(), w != 3000);
            let t = std::time::Instant::now();
            while !v.has(8, FIT) {
                v.update(0.01);
                assert!(t.elapsed().as_secs() < 30 && !v.slots[8].failed);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            assert_eq!(v.slots[8].fit, side);
        }
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn actual_size_and_back() {
        let Some((mut v, d)) = viewer_of("actual", 4000, 3000) else { return };
        std::fs::remove_dir_all(d).unwrap();
        let grid = v.target;
        v.back();
        assert_eq!(v.target, grid, "nowhere to go back from the grid");

        // From the grid: the photo under the cursor, and the same point of it.
        let at = |v: &Viewer, i: usize| v.target.to_screen(&v.grid.rects[i], v.screen);
        let r = at(&v, 7);
        let c = (r.x + r.w * 0.5, r.y + r.h * 0.5);
        v.cursor(c.0, c.1);
        v.actual_size();
        let big = at(&v, 7);
        assert!((big.w - 4000.0).abs() < 1e-6 && (big.h - 3000.0).abs() < 1e-6);
        assert!((big.x + big.w * 0.5 - c.0).abs() < 1e-6 && (big.y + big.h * 0.5 - c.1).abs() < 1e-6);
        let full = v.target;
        v.actual_size();
        assert_eq!(v.target, full, "a second press changes nothing");
        v.drag(-50.0, 20.0);
        v.back();
        assert!((v.target.upp / grid.upp - 1.0).abs() < 1e-9);

        // From an open photo: back to it, then to the grid. The corner does not show other photos.
        v.show(7);
        let open = v.target;
        v.cursor(0.0, 0.0);
        v.actual_size();
        let big = at(&v, 7);
        assert!(big.x <= 1e-6 && big.y <= 1e-6 && (big.w - 4000.0).abs() < 1e-6);
        v.back();
        assert_eq!(v.target, open);
        v.back();
        assert!((v.target.upp / grid.upp - 1.0).abs() < 1e-9);

        // After the arrows the old photo is forgotten.
        v.show(7);
        v.actual_size();
        v.step(1, 0);
        v.back();
        assert!((v.target.upp / grid.upp - 1.0).abs() < 1e-9);

        // After the wheel there is no remembered view, but there is still a way out.
        v.wheel(3.0);
        v.back();
        assert!((v.target.upp / grid.upp - 1.0).abs() < 1e-9);
    }

    #[test]
    fn tilting_the_wheel_keeps_the_way_back() {
        let Some(mut v) = viewer("tilt") else { return };
        let grid = v.target;
        let r = v.photo_rect(7);
        v.cursor(r.x + 5.0, r.y + 5.0);
        v.double_click();
        assert!(v.target.upp < grid.upp / 2.0);
        v.wheel(0.0);
        v.double_click();
        assert!((v.target.upp / grid.upp - 1.0).abs() < 1e-9);
    }
}
