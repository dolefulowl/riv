//! The ":" line: a path to type and the folders that match it. Knows nothing about the window.

use crate::loader::{Mip, is_image, natural};
use crate::text::{Canvas, Color, Font};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// How many folders are visible at once.
const ROWS: usize = 8;
/// A normal disk answers within this time, so the list does not blink. A sleeping one is not waited for.
const PATIENCE: Duration = Duration::from_millis(50);

const BACK: Color = [22, 24, 29];
const MARK: Color = [50, 58, 76];
const TEXT: Color = [226, 229, 236];
const DIM: Color = [138, 145, 160];

struct Folder {
    name: String,
    /// None until counted, or if the folder cannot be read.
    photos: Option<usize>,
}

enum Found {
    Folders(Vec<String>),
    Photos(usize, Option<usize>),
}

pub struct Prompt {
    input: String,
    /// Relative paths start here.
    base: PathBuf,
    home: PathBuf,
    /// The folder whose contents are listed.
    dir: PathBuf,
    folders: Vec<Folder>,
    /// Indices of the folders that match the input, the best first.
    shown: Vec<usize>,
    /// Position in `shown`. None: the typed folder itself.
    selected: Option<usize>,
    /// The folder to select once the list is there: the one we came up from.
    came_from: Option<String>,
    note: &'static str,
    /// The folder being read after Enter. Any further input cancels it.
    pub opening: Option<PathBuf>,
    found: Receiver<Found>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

/// Hidden folders are included, the filter decides about them.
fn folders(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut v: Vec<String> = entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink() && e.path().is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort_by_cached_key(|n| (natural(n), n.clone()));
    v
}

fn count(dir: &Path) -> Option<usize> {
    let photo = |e: &fs::DirEntry| is_image(&e.path()) && e.file_type().is_ok_and(|t| !t.is_dir());
    Some(fs::read_dir(dir).ok()?.flatten().filter(photo).count())
}

fn search(dir: PathBuf, tx: Sender<Found>, wake: Arc<dyn Fn() + Send + Sync>) {
    let names = folders(&dir);
    if tx.send(Found::Folders(names.clone())).is_err() {
        return;
    }
    wake();
    for (i, n) in names.iter().enumerate() {
        // The prompt has moved on or was closed.
        if tx.send(Found::Photos(i, count(&dir.join(n)))).is_err() {
            return;
        }
        wake();
    }
}

impl Prompt {
    pub fn new(dir: &Path, wake: Arc<dyn Fn() + Send + Sync>) -> Prompt {
        let home = std::env::home_dir().unwrap_or_default();
        Prompt::with_home(dir, home, wake)
    }

    fn with_home(dir: &Path, home: PathBuf, wake: Arc<dyn Fn() + Send + Sync>) -> Prompt {
        let dir = std::path::absolute(dir).unwrap_or(dir.to_path_buf());
        let mut p = Prompt {
            input: String::new(),
            base: dir.clone(),
            home,
            dir: dir.clone(),
            folders: Vec::new(),
            shown: Vec::new(),
            selected: None,
            came_from: None,
            note: "",
            opening: None,
            found: channel().1,
            wake,
        };
        p.input = p.show(&dir);
        p.list();
        p
    }

    /// The path as it is typed: with ~ and a slash at the end.
    fn show(&self, dir: &Path) -> String {
        let s = match dir.strip_prefix(&self.home) {
            Ok(rest) if !self.home.as_os_str().is_empty() => Path::new("~").join(rest),
            _ => dir.to_path_buf(),
        };
        let s = s.to_string_lossy();
        format!("{}/", s.trim_end_matches('/'))
    }

    fn expand(&self, s: &str) -> PathBuf {
        match s.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                self.home.join(rest.trim_start_matches('/'))
            }
            _ => self.base.join(s),
        }
    }

    /// The folder to list and the beginning of a name in it.
    fn split(&self) -> (PathBuf, &str) {
        match self.input.rfind('/') {
            Some(i) => (self.expand(&self.input[..=i]), &self.input[i + 1..]),
            None if self.input == "~" => (self.home.clone(), ""),
            None => (self.base.clone(), &self.input),
        }
    }

    fn list(&mut self) {
        let (tx, rx) = channel();
        self.found = rx;
        self.folders.clear();
        self.filter();
        let (dir, wake) = (self.dir.clone(), self.wake.clone());
        std::thread::spawn(move || search(dir, tx, wake));
        if let Ok(f) = self.found.recv_timeout(PATIENCE) {
            self.take(f);
        }
    }

    fn take(&mut self, f: Found) {
        match f {
            Found::Folders(names) => {
                self.folders = names.into_iter().map(|name| Folder { name, photos: None }).collect();
                self.filter();
            }
            Found::Photos(i, n) => self.folders[i].photos = n,
        }
    }

    /// Takes what the background search has found so far. true: there is something new to draw.
    pub fn poll(&mut self) -> bool {
        let mut new = false;
        while let Ok(f) = self.found.try_recv() {
            self.take(f);
            new = true;
        }
        new
    }

    fn filter(&mut self) {
        let part = self.split().1.to_lowercase();
        let mut v: Vec<(u8, usize)> = Vec::new();
        for (i, f) in self.folders.iter().enumerate() {
            let name = f.name.to_lowercase();
            if name.starts_with('.') && !part.starts_with('.') && self.came_from.as_ref() != Some(&f.name) {
                continue;
            }
            match name.find(&part) {
                Some(0) => v.push((if name == part { 0 } else { 1 }, i)),
                Some(_) => v.push((2, i)),
                None => {}
            }
        }
        v.sort_unstable();
        self.shown = v.into_iter().map(|(_, i)| i).collect();
        self.selected = match &self.came_from {
            Some(n) => self.shown.iter().position(|&i| self.folders[i].name == *n),
            None => (!part.is_empty() && !self.shown.is_empty()).then_some(0),
        };
    }

    fn changed(&mut self) {
        self.note = "";
        self.opening = None;
        let dir = self.split().0;
        if dir != self.dir {
            self.dir = dir;
            self.list();
        } else {
            self.filter();
        }
    }

    pub fn insert(&mut self, s: &str) {
        self.input.extend(s.chars().filter(|c| !c.is_control()));
        self.came_from = None;
        self.changed();
    }

    pub fn backspace(&mut self) {
        self.input.pop();
        self.came_from = None;
        self.changed();
    }

    /// Erases the last part of the path.
    pub fn erase_part(&mut self) {
        let s = self.input.trim_end_matches('/');
        self.input.truncate(s.rfind('/').map_or(0, |i| i + 1));
        self.came_from = None;
        self.changed();
    }

    pub fn clear(&mut self) {
        self.input.clear();
        self.came_from = None;
        self.changed();
    }

    /// Up from the first folder is the typed folder itself.
    pub fn step(&mut self, down: bool) {
        self.note = "";
        self.opening = None;
        self.selected = match (self.selected, down) {
            (None, true) => (!self.shown.is_empty()).then_some(0),
            (Some(i), true) => Some((i + 1).min(self.shown.len() - 1)),
            (i, false) => i.and_then(|i| i.checked_sub(1)),
        };
    }

    /// Lists the contents of the selected folder, or of the first one.
    pub fn inside(&mut self) {
        if let Some(&i) = self.shown.get(self.selected.unwrap_or(0)) {
            self.input = self.show(&self.dir.join(&self.folders[i].name));
            self.came_from = None;
            self.changed();
        }
    }

    pub fn parent(&mut self) {
        // "a/.." has no name of its own.
        let dir = match self.dir.file_name() {
            Some(_) => self.dir.clone(),
            None => self.dir.canonicalize().unwrap_or(self.dir.clone()),
        };
        if let Some(up) = dir.parent() {
            self.input = self.show(up);
            self.came_from = dir.file_name().map(|n| n.to_string_lossy().into_owned());
            self.changed();
        }
    }

    /// Enter: the folder to read, if there is one.
    pub fn open(&mut self) -> Option<PathBuf> {
        if self.opening.is_some() {
            return None;
        }
        let dir = match self.selected {
            Some(i) => self.dir.join(&self.folders[self.shown[i]].name),
            None => self.expand(&self.input),
        };
        if !dir.is_dir() {
            self.note = "no such folder";
            return None;
        }
        self.note = "opening…";
        self.opening = Some(dir.clone());
        Some(dir)
    }

    pub fn nothing_found(&mut self) {
        self.opening = None;
        self.note = "no photos in this folder";
    }

    /// The panel as a picture. scale is that of the monitor.
    pub fn panel(&self, font: &Font, scale: f64, max_width: u32) -> Mip {
        let size = (20.0 * scale) as f32;
        let (line, pad) = ((size * 1.5).round(), (size * 0.6).round());
        let w = ((760.0 * scale) as u32).clamp(1, max_width.max(1));
        let rows = self.shown.len().min(ROWS);
        let mut c = Canvas::new(w, (line * (rows + 1) as f32 + pad) as u32, BACK, 252);
        let width = w as f32;
        let mut y = (pad / 2.0).round();
        let top = self.selected.unwrap_or(0).saturating_sub(ROWS / 2).min(self.shown.len() - rows);
        for k in top..top + rows {
            let f = &self.folders[self.shown[k]];
            if self.selected == Some(k) {
                c.fill(0, y as i32, w as i32, line as i32, MARK);
            }
            let n = f.photos.map_or(String::new(), |n| n.to_string());
            let right = width - pad - font.width(size, &n);
            c.text(font, size, (right, y, line), &n, DIM);
            let left = pad + font.width(size, ":");
            let name = font.fit(size, &f.name, right - pad - left, false);
            c.text(font, size, (left, y, line), &name, TEXT);
            y += line;
        }
        let right = width - pad - font.width(size, self.note);
        c.text(font, size, (right, y, line), self.note, DIM);
        c.text(font, size, (pad, y, line), ":", DIM);
        let left = pad + font.width(size, ":");
        let input = font.fit(size, &self.input, right - pad - left, true);
        c.text(font, size, (left, y, line), &input, TEXT);
        let caret = left + font.width(size, &input) + size * 0.06;
        c.fill(caret as i32, (y + line * 0.18) as i32, (scale * 2.0).round() as i32, (line * 0.64) as i32, TEXT);
        c.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the check in a home folder with a few photo folders, then removes it.
    fn with(name: &str, check: impl FnOnce(Prompt, &Path)) {
        let d = std::env::temp_dir().join(format!("riv-prompt-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for f in ["pics/2026-10 Карпаты", "pics/2026-2", "pics/Old 2026-1", "pics/.hidden", "empty"] {
            fs::create_dir_all(d.join(f)).unwrap();
        }
        for f in ["1.jpg", "2.PNG", "notes.txt"] {
            fs::write(d.join("pics/2026-2").join(f), "").unwrap();
        }
        check(Prompt::with_home(&d.join("pics"), d.clone(), Arc::new(|| ())), &d);
        fs::remove_dir_all(d).unwrap();
    }

    /// Waits for the list and the counters, as a slow disk may need more than PATIENCE.
    fn wait(p: &mut Prompt) {
        while let Ok(f) = p.found.recv() {
            p.take(f);
        }
    }

    fn names(p: &Prompt) -> Vec<&str> {
        p.shown.iter().map(|&i| p.folders[i].name.as_str()).collect()
    }

    #[test]
    fn typing_filters_the_folders() {
        with("filter", |mut p, d| {
            wait(&mut p);
            assert_eq!((p.input.as_str(), p.selected), ("~/pics/", None));
            assert_eq!(names(&p), ["2026-2", "2026-10 Карпаты", "Old 2026-1"]);
            assert_eq!(p.folders[p.shown[0]].photos, Some(2));
            p.insert("2026-1");
            assert_eq!(names(&p), ["2026-10 Карпаты", "Old 2026-1"], "names that begin with it go first");
            assert_eq!(p.open(), Some(d.join("pics/2026-10 Карпаты")));
            p.erase_part();
            p.insert("КАРП");
            assert_eq!(names(&p), ["2026-10 Карпаты"]);
            p.erase_part();
            p.insert(".");
            assert!(names(&p).contains(&".hidden"));
            p.insert("nothing");
            assert_eq!((names(&p).len(), p.open(), p.note), (0, None, "no such folder"));
        });
    }

    #[test]
    fn arrows_walk_the_tree() {
        with("walk", |mut p, d| {
            wait(&mut p);
            assert_eq!(p.open(), Some(d.join("pics")), "nothing is selected: the typed folder itself");
            p.step(true);
            p.step(true);
            assert!(p.opening.is_none(), "moving on cancels opening");
            assert_eq!(p.open(), Some(d.join("pics/2026-10 Карпаты")));
            (0..9).for_each(|_| p.step(true));
            assert_eq!(p.selected, Some(2));
            (0..9).for_each(|_| p.step(false));
            assert_eq!(p.selected, None);

            p.parent();
            wait(&mut p);
            assert_eq!((p.input.as_str(), names(&p)), ("~/", vec!["empty", "pics"]));
            assert_eq!(p.selected, Some(1), "the folder we came from");
            p.inside();
            wait(&mut p);
            assert_eq!((p.input.as_str(), p.shown.len(), p.selected), ("~/pics/", 3, None));

            (0..99).for_each(|_| p.parent());
            wait(&mut p);
            assert_eq!(p.input, "/");
        });
    }

    #[test]
    fn paths_can_be_typed_from_scratch() {
        with("typed", |mut p, d| {
            p.clear();
            p.insert("~");
            wait(&mut p);
            assert_eq!(names(&p), ["empty", "pics"]);
            p.insert("/pics");
            assert_eq!(p.open(), Some(d.join("pics")));
            p.clear();
            p.insert(&format!("{}/pics/../emp", d.display()));
            wait(&mut p);
            assert_eq!(names(&p), ["empty"]);
            p.clear();
            p.insert("2026-2");
            wait(&mut p);
            assert_eq!(p.open(), Some(d.join("pics/2026-2")), "relative to the current folder");
        });
    }
}
