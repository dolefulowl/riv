//! Grid layout and camera. No window or GPU here, so it is easy to test.
//! World coordinates: one cell is 1.0 wide.

pub const GAP: f64 = 0.03;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    pub fn intersects(&self, o: &Rect) -> bool {
        self.x < o.x + o.w && o.x < self.x + self.w && self.y < o.y + o.h && o.y < self.y + self.h
    }
    pub fn grow(&self, dx: f64, dy: f64) -> Rect {
        Rect { x: self.x - dx, y: self.y - dy, w: self.w + 2.0 * dx, h: self.h + 2.0 * dy }
    }
}

pub struct Grid {
    pub cols: usize,
    pub rects: Vec<Rect>,
    pub w: f64,
    pub h: f64,
    /// Offset of a grid copy at which the next row continues the current one on the right.
    pub wrap: (f64, f64),
}

impl Grid {
    /// Photos are fitted into equal cells whole, without cropping.
    pub fn new(sizes: &[(u32, u32)], cols: usize) -> Grid {
        let cols = cols.clamp(1, sizes.len().max(1));
        let cell_h = cell_height(sizes);
        let rects = sizes
            .iter()
            .enumerate()
            .map(|(i, &(w, h))| {
                let (cx, cy) = ((i % cols) as f64 * (1.0 + GAP), (i / cols) as f64 * (cell_h + GAP));
                let k = (1.0 / w as f64).min(cell_h / h as f64);
                let (pw, ph) = (w as f64 * k, h as f64 * k);
                Rect { x: cx + (1.0 - pw) / 2.0, y: cy + (cell_h - ph) / 2.0, w: pw, h: ph }
            })
            .collect();
        let rows = sizes.len().div_ceil(cols).max(1);
        Grid {
            cols,
            rects,
            w: cols as f64 * (1.0 + GAP) - GAP,
            h: rows as f64 * (cell_h + GAP) - GAP,
            wrap: (cols as f64 * (1.0 + GAP), -(cell_h + GAP)),
        }
    }

    /// The number of columns at which the grid fits the screen at the largest size,
    /// while a cell is never narrower than min_px.
    pub fn best_cols(sizes: &[(u32, u32)], screen: (f64, f64), min_px: f64) -> usize {
        let n = sizes.len().max(1);
        let max_cols = ((screen.0 / min_px) as usize).clamp(1, n);
        let cell_h = cell_height(sizes);
        let scale = |c: usize| {
            let rows = n.div_ceil(c) as f64;
            (screen.0 / (c as f64 * (1.0 + GAP))).min(screen.1 / (rows * (cell_h + GAP)))
        };
        (1..=max_cols).max_by(|&a, &b| scale(a).total_cmp(&scale(b))).unwrap_or(1)
    }

    pub fn hit(&self, x: f64, y: f64) -> Option<usize> {
        self.rects.iter().position(|r| r.contains(x, y))
    }
}

/// Cell height from the median aspect ratio of the photos.
fn cell_height(sizes: &[(u32, u32)]) -> f64 {
    let mut a: Vec<f64> = sizes.iter().map(|&(w, h)| h as f64 / w as f64).collect();
    a.sort_by(f64::total_cmp);
    a.get(a.len() / 2).copied().unwrap_or(0.75).clamp(0.5, 1.5)
}

/// The camera stores its center and world units per pixel. All three numbers are
/// interpolated linearly, so the point under the cursor stays put while zooming.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub x: f64,
    pub y: f64,
    pub upp: f64,
}

impl Camera {
    pub fn fit(r: &Rect, screen: (f64, f64), margin: f64) -> Camera {
        let (x, y) = r.center();
        let upp = (r.w / screen.0).max(r.h / screen.1) * margin;
        Camera { x, y, upp }
    }
    pub fn to_world(&self, p: (f64, f64), screen: (f64, f64)) -> (f64, f64) {
        (self.x + (p.0 - screen.0 / 2.0) * self.upp, self.y + (p.1 - screen.1 / 2.0) * self.upp)
    }
    pub fn to_screen(&self, r: &Rect, screen: (f64, f64)) -> Rect {
        let s = 1.0 / self.upp;
        Rect {
            x: (r.x - self.x) * s + screen.0 / 2.0,
            y: (r.y - self.y) * s + screen.1 / 2.0,
            w: r.w * s,
            h: r.h * s,
        }
    }
    pub fn zoom_at(&mut self, p: (f64, f64), screen: (f64, f64), upp: f64) {
        let w = self.to_world(p, screen);
        self.x = w.0 - (p.0 - screen.0 / 2.0) * upp;
        self.y = w.1 - (p.1 - screen.1 / 2.0) * upp;
        self.upp = upp;
    }
    pub fn lerp(&self, to: &Camera, k: f64) -> Camera {
        let f = |a: f64, b: f64| a + (b - a) * k;
        Camera { x: f(self.x, to.x), y: f(self.y, to.y), upp: f(self.upp, to.upp) }
    }
    /// Distance to another camera in pixels, measured at the screen edge.
    pub fn distance_px(&self, o: &Camera, screen: (f64, f64)) -> f64 {
        let zoom = (self.upp / o.upp - 1.0).abs() * screen.0.max(screen.1) / 2.0;
        ((self.x - o.x).abs() + (self.y - o.y).abs()) / o.upp + zoom
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const S: (f64, f64) = (1920.0, 1080.0);

    #[test]
    fn photos_keep_aspect_and_do_not_overlap() {
        let sizes = [(6000, 4000), (4000, 6000), (100, 3000), (3000, 100), (800, 800)];
        let g = Grid::new(&sizes, 2);
        for (i, r) in g.rects.iter().enumerate() {
            let want = sizes[i].0 as f64 / sizes[i].1 as f64;
            assert!((r.w / r.h / want - 1.0).abs() < 1e-9);
            assert!(g.rects[i + 1..].iter().all(|o| !r.intersects(o)));
        }
    }

    #[test]
    fn next_row_continues_current_one() {
        let g = Grid::new(&[(3, 2); 9], 3);
        for i in [2, 5] {
            let (a, b) = (g.rects[i], g.rects[i + 1]);
            assert!((b.x + g.wrap.0 - (a.x + a.w) - GAP).abs() < 1e-9);
            assert!((b.y + g.wrap.1 - a.y).abs() < 1e-9);
        }
    }

    #[test]
    fn zoom_keeps_point_under_cursor_during_animation() {
        let from = Camera { x: 3.0, y: 2.0, upp: 0.01 };
        let p = (1500.0, 200.0);
        let before = from.to_world(p, S);
        let mut to = from;
        to.zoom_at(p, S, 0.0004);
        for i in 0..=10 {
            let w = from.lerp(&to, i as f64 / 10.0).to_world(p, S);
            assert!((w.0 - before.0).abs() < 1e-9 && (w.1 - before.1).abs() < 1e-9);
        }
    }

    #[test]
    fn best_cols_is_sane() {
        assert_eq!(Grid::best_cols(&[(3, 2)], S, 200.0), 1);
        let many = vec![(3, 2); 5000];
        assert!(Grid::best_cols(&many, S, 200.0) <= 9);
    }
}
