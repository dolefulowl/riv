mod bench;
mod browser;
mod gpu;
mod layout;
mod loader;
mod single;
mod text;
mod tiles;
mod viewer;
mod window;

use std::path::PathBuf;

const HELP: &str = "riv - view a folder of photos as a grid

  riv <folders or files...>

Wheel: zoom to the cursor, left button: move, double click: fit a photo to the screen,
arrows: choose a photo in the grid, Enter: open it, right Shift: one step back,
arrows with an open photo: its neighbors, after zooming in: move over the photo,
Del/End or +/-: zoom an open photo in and out, +/- in the grid: number of columns,
Backspace or : (colon): browse folders, q or Esc: quit.

Folders: arrows: choose, Enter: open the photos, Tab: look inside, right Shift: one level up,
letters: show only the folders with them in the name, Ctrl+V: go to a copied path,
Ctrl+A: select the path to copy it (Ctrl+C) or to type another one and press Enter, Esc: close.

  --open <photo>    open a photo and browse its folder; all such launches share one window
  --browse <folder> start with the folders inside it (default: the current folder)
  --cache <folder>  where to keep thumbnails (default: ~/.cache/riv)
  --bench <folder>  benchmark without a window, frame captures go to the given folder";

/// Large buffers (whole pictures) go back to the system at once. Otherwise glibc
/// keeps up to 64 MB of free memory per thread.
#[cfg(target_env = "gnu")]
fn return_big_buffers() {
    const M_MMAP_THRESHOLD: i32 = -3;
    unsafe extern "C" {
        fn mallopt(param: i32, value: i32) -> i32;
    }
    unsafe { mallopt(M_MMAP_THRESHOLD, 1 << 20) };
}
#[cfg(not(target_env = "gnu"))]
fn return_big_buffers() {}

fn main() {
    return_big_buffers();
    let mut paths = Vec::new();
    let mut cache = None;
    let mut bench_out = None;
    let mut open = false;
    let mut browse = false;
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("-h" | "--help") => return println!("{HELP}"),
            Some("--open") => open = true,
            Some("--browse") => browse = true,
            Some("--cache") => cache = args.next().map(PathBuf::from),
            Some("--bench") => bench_out = args.next().map(PathBuf::from),
            _ => paths.push(PathBuf::from(a)),
        }
    }
    if paths.is_empty() && !browse {
        eprintln!("{HELP}");
        std::process::exit(2);
    }
    let cache = cache.unwrap_or_else(|| {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache"))
            .join("riv")
    });
    if let Err(e) = std::fs::create_dir_all(&cache) {
        eprintln!("cache {} is unavailable: {e}", cache.display());
    }
    // Two cores are left to the system.
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).saturating_sub(2).clamp(2, 8);
    if browse {
        let path = paths.first().cloned().unwrap_or(PathBuf::from("."));
        let Some(place) = browser::Place::find(&path) else {
            cannot_open(&[path]);
            std::process::exit(1);
        };
        return window::run(Vec::new(), None, Some(place), cache, threads, None);
    }
    if open {
        return open_photo(paths, cache, threads);
    }
    let t = std::time::Instant::now();
    let (photos, errors) = loader::scan(&paths);
    for e in &errors {
        eprintln!("skipped {e}");
    }
    if photos.is_empty() {
        eprintln!("no suitable pictures (JPEG, PNG, WebP)");
        std::process::exit(1);
    }
    match bench_out {
        Some(out) => {
            println!("headers of {} photos: {:.1} ms", photos.len(), t.elapsed().as_secs_f64() * 1e3);
            bench::run(photos, cache, threads, &out)
        }
        None => window::run(photos, None, None, cache, threads, None),
    }
}

/// A click on a photo in the file manager.
fn open_photo(paths: Vec<PathBuf>, cache: PathBuf, threads: usize) {
    let mut paths: Vec<PathBuf> = paths.iter().map(|p| std::path::absolute(p).unwrap_or(p.clone())).collect();
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let clicks = match &runtime {
        Some(dir) => match single::hand_over(dir, &paths) {
            Ok(None) => return,
            // Before the scan: it may take longer than the next launch is ready to wait.
            Ok(l) => l.map(single::serve),
            Err(e) => {
                eprintln!("using a separate window: {e}");
                None
            }
        },
        None => None,
    };
    let (photos, start) = loop {
        let found = loader::scan_open(&paths);
        if !found.0.is_empty() {
            break found;
        }
        cannot_open(&paths);
        // Another photo may have been clicked meanwhile. The lock keeps new clicks waiting until we exit.
        let _lock = runtime.as_deref().map(single::lock);
        match clicks.as_ref().and_then(|c| c.try_recv().ok()) {
            Some(next) => paths = next,
            None => std::process::exit(1),
        }
    };
    window::run(photos, start, None, cache, threads, clicks.map(|c| (c, "riv-photo")));
}

/// stderr is not visible from the file manager, so a notification reports the error.
pub fn cannot_open(paths: &[PathBuf]) {
    let name = paths.first().and_then(|p| p.file_name()).unwrap_or_default().to_string_lossy().into_owned();
    eprintln!("cannot read {name}");
    let _ = std::process::Command::new("notify-send")
        .args(["-a", "riv", "-t", "4000", "--", "riv: cannot read the photo", &name])
        .status();
}
