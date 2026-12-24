//! Shrinks frame captures and puts them on one contact sheet.
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let mut sheet = image::RgbaImage::new(1280 * 2, 720 * a[1..].len().div_ceil(2) as u32);
    for (i, p) in a[1..].iter().enumerate() {
        let t = image::open(p).unwrap().thumbnail(1270, 710).into_rgba8();
        image::imageops::replace(&mut sheet, &t, (i as i64 % 2) * 1280, (i as i64 / 2) * 720);
    }
    sheet.save(&a[0]).unwrap();
}
