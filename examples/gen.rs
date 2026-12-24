//! Test photos: 24 MP, a frame number, a fine grid for checking sharpness.
use image::{Rgb, RgbImage};
use std::path::PathBuf;

const SEG: [u8; 10] = [0x77, 0x24, 0x5d, 0x6d, 0x2e, 0x6b, 0x7b, 0x25, 0x7f, 0x6f];

fn digit(img: &mut RgbImage, d: usize, x: u32, y: u32, s: u32) {
    let t = s / 5;
    let bars = [(0, 0, s, t), (0, 0, t, s), (s - t, 0, t, s), (0, s - t / 2, s, t), (0, s, t, s), (s - t, s, t, s), (0, 2 * s - t, s, t)];
    for (i, b) in bars.iter().enumerate() {
        if SEG[d] >> i & 1 == 1 {
            for yy in 0..b.3 {
                for xx in 0..b.2 {
                    img.put_pixel(x + b.0 + xx, y + b.1 + yy, Rgb([255; 3]));
                }
            }
        }
    }
}

fn picture(n: usize, w: u32, h: u32) -> RgbImage {
    let hue = n as f32 * 0.7;
    let mut img = RgbImage::from_fn(w, h, |x, y| {
        let (u, v) = (x as f32 / w as f32, y as f32 / h as f32);
        let wave = ((x as f32 * 0.02).sin() * (y as f32 * 0.017).cos() * 30.0) as i32;
        // The noise looks like grain and gives the JPEGs a realistic size.
        let grain = ((x.wrapping_mul(374761393) ^ y.wrapping_mul(668265263)).wrapping_mul(1274126177) >> 28) as i32;
        let c = |p: f32| (110.0 + 80.0 * (hue + p + u * 2.0 + v).sin()) as i32 + wave + grain;
        let line = x % 200 < 2 || y % 200 < 2;
        let f = |p| if line { 20 } else { c(p).clamp(0, 255) as u8 };
        Rgb([f(0.0), f(2.1), f(4.2)])
    });
    let s = w.min(h) / 5;
    digit(&mut img, n / 10 % 10, w / 2 - s - s / 5, h / 2 - s, s);
    digit(&mut img, n % 10, w / 2 + s / 5, h / 2 - s, s);
    img
}

fn main() {
    let out = PathBuf::from(std::env::args().nth(1).expect("output folder"));
    let n: usize = std::env::args().nth(2).map_or(60, |s| s.parse().unwrap());
    std::fs::create_dir_all(&out).unwrap();
    std::thread::scope(|s| {
        for t in 0..8 {
            let out = &out;
            s.spawn(move || {
                for i in (t..n).step_by(8) {
                    let (w, h) = if i % 7 == 3 { (4000, 6000) } else { (6000, 4000) };
                    let img = picture(i, w, h);
                    let f = std::fs::File::create(out.join(format!("img{i:03}.jpg"))).unwrap();
                    image::codecs::jpeg::JpegEncoder::new_with_quality(std::io::BufWriter::new(f), 90).encode_image(&img).unwrap();
                }
            });
        }
    });
    // Special cases.
    let mut a = image::DynamicImage::from(picture(90, 1600, 1200)).into_rgba8();
    a.enumerate_pixels_mut().for_each(|(x, _, p)| p.0[3] = (x * 255 / 1600) as u8);
    a.save(out.join("x-alpha.png")).unwrap();
    picture(91, 1500, 1000).save(out.join("x-lossless.webp")).unwrap();
    picture(92, 40, 30).save(out.join("x-tiny.png")).unwrap();
    picture(93, 12000, 400).save(out.join("x-pano.png")).unwrap();
    // Sideways by EXIF: orientation 6, must be shown upright.
    let mut j = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut j).encode_image(&picture(94, 3000, 2000)).unwrap();
    let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    j.splice(2..2, exif.iter().copied());
    std::fs::write(out.join("x-exif-rotated.jpg"), &j).unwrap();
    // A truncated file and one that is not an image at all.
    let full = std::fs::read(out.join("x-alpha.png")).unwrap();
    std::fs::write(out.join("x-truncated.png"), &full[..full.len() / 3]).unwrap();
    std::fs::write(out.join("x-garbage.jpg"), b"not an image").unwrap();
}
