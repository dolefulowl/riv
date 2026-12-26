//! Text for the folder browser, drawn on the CPU into a small picture.

use crate::loader::Mip;
use ab_glyph::{Font as _, FontVec, PxScale, ScaleFont, point};

pub type Color = [u8; 3];

pub struct Font(FontVec);

impl Font {
    /// The system sans-serif font. fontconfig is asked through its own tool to avoid a dependency.
    pub fn system() -> Result<Font, String> {
        let out = std::process::Command::new("fc-match")
            .args(["-f", "%{index}\n%{file}", "sans-serif"])
            .output()
            .map_err(|e| format!("fc-match: {e}"))?;
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        let (index, file) = out.split_once('\n').ok_or("fc-match found no font")?;
        // The upper half is the instance of a variable font.
        let index = index.parse::<u32>().unwrap_or(0) & 0xffff;
        let data = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
        FontVec::try_from_vec_and_index(data, index).map(Font).map_err(|e| format!("{file}: {e}"))
    }

    pub fn width(&self, size: f32, s: &str) -> f32 {
        let f = self.0.as_scaled(PxScale::from(size));
        s.chars().map(|c| f.h_advance(f.glyph_id(c))).sum()
    }

    /// Shortens the text to the width: the end is cut off, or the beginning if keep_end is set.
    pub fn fit(&self, size: f32, s: &str, width: f32, keep_end: bool) -> String {
        if self.width(size, s) <= width {
            return s.to_string();
        }
        let mut left = width - self.width(size, "…");
        let mut fits = |c: &char| {
            left -= self.width(size, c.encode_utf8(&mut [0; 4]));
            left >= 0.0
        };
        if keep_end {
            let end: Vec<char> = s.chars().rev().take_while(&mut fits).collect();
            std::iter::once('…').chain(end.into_iter().rev()).collect()
        } else {
            s.chars().take_while(&mut fits).chain(['…']).collect()
        }
    }
}

pub struct Canvas {
    w: u32,
    h: u32,
    data: Vec<u8>,
}

impl Canvas {
    pub fn new(w: u32, h: u32, [r, g, b]: Color, alpha: u8) -> Canvas {
        Canvas { w, h, data: [r, g, b, alpha].repeat(w as usize * h as usize) }
    }

    fn blend(&mut self, x: i32, y: i32, c: Color, k: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 {
            return;
        }
        let at = (y as usize * self.w as usize + x as usize) * 4;
        for (d, c) in self.data[at..at + 3].iter_mut().zip(c) {
            *d = (*d as f32 + (c as f32 - *d as f32) * k.min(1.0)).round() as u8;
        }
    }

    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: Color) {
        for y in y..y + h {
            (x..x + w).for_each(|x| self.blend(x, y, c, 1.0));
        }
    }

    /// One line, vertically centered in the band that starts at y and is h tall.
    pub fn text(&mut self, font: &Font, size: f32, (mut x, y, h): (f32, f32, f32), s: &str, c: Color) {
        let f = font.0.as_scaled(PxScale::from(size));
        let base = (y + (h + f.ascent() + f.descent()) / 2.0).round();
        for ch in s.chars() {
            let id = f.glyph_id(ch);
            let glyph = id.with_scale_and_position(PxScale::from(size), point(x, base));
            x += f.h_advance(id);
            if let Some(o) = font.0.outline_glyph(glyph) {
                let b = o.px_bounds();
                let (x0, y0) = (b.min.x as i32, b.min.y as i32);
                o.draw(|gx, gy, k| self.blend(x0 + gx as i32, y0 + gy as i32, c, k));
            }
        }
    }

    pub fn finish(self) -> Mip {
        Mip { w: self.w, h: self.h, data: self.data }
    }
}
