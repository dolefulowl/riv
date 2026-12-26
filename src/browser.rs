//! Browsing folders: where we are, which folders are there, which one is chosen.
//! Knows nothing about the window, tiles.rs draws it.

use crate::loader::{is_image, natural};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// A normal disk answers within this time, so the tiles do not blink. A sleeping one is not waited for.
const PATIENCE: Duration = Duration::from_millis(50);

#[derive(Default)]
pub struct Folder {
    pub name: String,
    /// None until counted, or if the folder cannot be read.
    pub photos: Option<usize>,
    /// Photos for the cover: four, one or none.
    pub covers: Vec<PathBuf>,
}

enum Found {
    Folders(Vec<String>),
    Photos(usize, Option<(usize, Vec<PathBuf>)>),
}

pub struct Browser {
    /// The folder whose contents are shown.
    pub dir: PathBuf,
    /// Typed text: only the folders with it in the name are shown.
    pub filter: String,
    folders: Vec<Folder>,
    /// Indices of the folders that match the filter, the best first.
    shown: Vec<usize>,
    /// Position in `shown`. None: the current folder itself.
    pub selected: Option<usize>,
    /// The folder list has been read.
    listed: bool,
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

/// The number of photos and the ones for the cover, spread evenly over the folder.
fn count(dir: &Path) -> Option<(usize, Vec<PathBuf>)> {
    let photo = |e: &fs::DirEntry| is_image(&e.path()) && e.file_type().is_ok_and(|t| !t.is_dir());
    let mut v: Vec<PathBuf> = fs::read_dir(dir).ok()?.flatten().filter(photo).map(|e| e.path()).collect();
    v.sort_by_cached_key(|p| natural(&p.file_name().unwrap_or_default().to_string_lossy()));
    let covers = if v.len() < 4 { 1 } else { 4 };
    Some((v.len(), (0..covers).filter_map(|k| v.get(k * v.len() / covers).cloned()).collect()))
}

fn search(dir: PathBuf, tx: Sender<Found>, wake: Arc<dyn Fn() + Send + Sync>) {
    let names = folders(&dir);
    if tx.send(Found::Folders(names.clone())).is_err() {
        return;
    }
    wake();
    for (i, n) in names.iter().enumerate() {
        // The browser has moved on or was closed.
        if tx.send(Found::Photos(i, count(&dir.join(n)))).is_err() {
            return;
        }
        wake();
    }
}

impl Browser {
    /// Starts one level above the folder, with the folder chosen: its neighbors are around it.
    pub fn new(folder: &Path, wake: Arc<dyn Fn() + Send + Sync>) -> Browser {
        let mut b = Browser {
            dir: std::path::absolute(folder).unwrap_or(folder.to_path_buf()),
            filter: String::new(),
            folders: Vec::new(),
            shown: Vec::new(),
            selected: None,
            listed: false,
            came_from: None,
            note: "",
            opening: None,
            found: channel().1,
            wake,
        };
        if b.dir.parent().is_some() {
            b.parent();
        } else {
            b.list();
        }
        b
    }

    fn list(&mut self) {
        let (tx, rx) = channel();
        self.found = rx;
        self.folders.clear();
        self.listed = false;
        self.apply();
        let (dir, wake) = (self.dir.clone(), self.wake.clone());
        std::thread::spawn(move || search(dir, tx, wake));
        if let Ok(f) = self.found.recv_timeout(PATIENCE) {
            self.take(f);
        }
    }

    fn take(&mut self, f: Found) {
        match f {
            Found::Folders(names) => {
                self.folders = names.into_iter().map(|name| Folder { name, ..Default::default() }).collect();
                self.listed = true;
                self.apply();
            }
            Found::Photos(i, Some((n, covers))) => {
                (self.folders[i].photos, self.folders[i].covers) = (Some(n), covers);
            }
            Found::Photos(_, None) => {}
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

    /// Applies the filter. Hidden folders appear when it begins with a dot.
    fn apply(&mut self) {
        let part = self.filter.to_lowercase();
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

    /// Any input makes the previous message and opening outdated.
    fn touch(&mut self) {
        self.note = "";
        self.opening = None;
    }

    pub fn insert(&mut self, s: &str) {
        self.touch();
        self.filter.extend(s.chars().filter(|c| !c.is_control()));
        self.came_from = None;
        self.apply();
    }

    /// Erases the filter; when there is none, goes one level up.
    pub fn backspace(&mut self) {
        if self.filter.pop().is_none() {
            return self.parent();
        }
        self.touch();
        self.apply();
    }

    /// Moves over the tiles. Back from the first row is the current folder itself.
    pub fn step(&mut self, dx: i32, dy: i32, cols: usize) {
        self.touch();
        let (n, cols) = (self.shown.len() as i64, cols as i64);
        self.selected = match self.selected {
            None if dx + dy > 0 && n > 0 => Some(0),
            None => None,
            Some(i) => {
                let i = i as i64;
                let to = i + dx as i64 + dy as i64 * cols;
                // The last row may be shorter than the one above it.
                let to = if to < n { to } else if i / cols < (n - 1) / cols { n - 1 } else { i };
                usize::try_from(to).ok()
            }
        };
    }

    pub fn select(&mut self, k: usize) {
        self.touch();
        self.selected = Some(k);
    }

    pub fn len(&self) -> usize {
        self.shown.len()
    }

    pub fn folder(&self, k: usize) -> &Folder {
        &self.folders[self.shown[k]]
    }

    pub fn note(&self) -> &'static str {
        if self.note.is_empty() && self.listed && self.shown.is_empty() { "no folders here" } else { self.note }
    }

    /// Shows another folder. If it is above the current one, the way back down is chosen.
    pub fn go(&mut self, dir: PathBuf) {
        self.touch();
        let below = self.dir.strip_prefix(&dir).ok().and_then(|rest| rest.iter().next());
        self.came_from = below.map(|n| n.to_string_lossy().into_owned());
        self.filter.clear();
        self.dir = dir;
        self.list();
    }

    /// Looks inside the selected folder, or the first one.
    pub fn inside(&mut self) {
        if let Some(&i) = self.shown.get(self.selected.unwrap_or(0)) {
            self.go(self.dir.join(&self.folders[i].name));
        }
    }

    pub fn parent(&mut self) {
        if let Some(up) = self.dir.parent() {
            self.go(up.to_path_buf());
        }
    }

    /// Enter: the folder to read, if there is one. A chosen folder without photos is looked into instead.
    pub fn open(&mut self) -> Option<PathBuf> {
        if self.opening.is_some() {
            return None;
        }
        let dir = match self.selected {
            Some(i) if self.folder(i).photos == Some(0) => {
                self.inside();
                return None;
            }
            Some(i) => self.dir.join(&self.folder(i).name),
            None => self.dir.clone(),
        };
        self.note = "opening…";
        self.opening = Some(dir.clone());
        Some(dir)
    }

    pub fn nothing_found(&mut self) {
        self.opening = None;
        self.note = "no photos in this folder";
    }

    /// The path as links: a name and the folder it leads to. The home folder is a single ~.
    pub fn path(&self) -> Vec<(String, PathBuf)> {
        let home = std::env::home_dir().filter(|h| h.parent().is_some());
        let mut v = Vec::new();
        for dir in self.dir.ancestors() {
            if home.as_deref() == Some(dir) {
                v.push(("~".into(), dir.to_path_buf()));
                break;
            }
            let name = dir.file_name().map_or("/".into(), |n| n.to_string_lossy().into_owned());
            v.push((name, dir.to_path_buf()));
        }
        v.reverse();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the check with a few photo folders, one level above "pics/2026-2", then removes them.
    fn with(name: &str, check: impl FnOnce(Browser, &Path)) {
        let d = std::env::temp_dir().join(format!("riv-browser-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for f in ["pics/2026-10 Карпаты", "pics/2026-2", "pics/Old 2026-1", "pics/.hidden", "empty"] {
            fs::create_dir_all(d.join(f)).unwrap();
        }
        for f in ["1.jpg", "2.PNG", "notes.txt"] {
            fs::write(d.join("pics/2026-2").join(f), "").unwrap();
        }
        let mut b = Browser::new(&d.join("pics/2026-2"), Arc::new(|| ()));
        wait(&mut b);
        check(b, &d);
        fs::remove_dir_all(d).unwrap();
    }

    /// Waits for the list and the counters, as a slow disk may need more than PATIENCE.
    fn wait(b: &mut Browser) {
        while let Ok(f) = b.found.recv() {
            b.take(f);
        }
    }

    fn names(b: &Browser) -> Vec<&str> {
        (0..b.len()).map(|k| b.folder(k).name.as_str()).collect()
    }

    #[test]
    fn typing_filters_the_folders() {
        with("filter", |mut b, d| {
            assert_eq!(names(&b), ["2026-2", "2026-10 Карпаты", "Old 2026-1"]);
            assert_eq!((&b.dir, b.selected), (&d.join("pics"), Some(0)), "the folder we were in is chosen");
            assert_eq!((b.folder(0).photos, b.folder(1).photos), (Some(2), Some(0)));
            assert_eq!(b.folder(0).covers, [d.join("pics/2026-2/1.jpg")]);
            b.insert("2026-1");
            assert_eq!(names(&b), ["2026-10 Карпаты", "Old 2026-1"], "names that begin with it go first");
            assert_eq!(b.selected, Some(0));
            (0..6).for_each(|_| b.backspace());
            assert_eq!((b.len(), &b.dir), (3, &d.join("pics")));
            b.insert("КАРП");
            assert_eq!(names(&b), ["2026-10 Карпаты"]);
            (0..4).for_each(|_| b.backspace());
            b.insert(".");
            assert!(names(&b).contains(&".hidden"));
            b.insert("nothing");
            assert_eq!((b.len(), b.note()), (0, "no folders here"));
            (0..8).for_each(|_| b.backspace());
            b.backspace();
            assert_eq!(&b.dir, d, "with nothing to erase it goes up");
        });
    }

    #[test]
    fn a_cover_shows_the_whole_folder() {
        with("covers", |_, d| {
            for i in 1..=12 {
                fs::write(d.join("empty").join(format!("{i}.jpg")), "").unwrap();
            }
            let (n, covers) = count(&d.join("empty")).unwrap();
            let want = ["1.jpg", "4.jpg", "7.jpg", "10.jpg"].map(|f| d.join("empty").join(f));
            assert_eq!((n, covers), (12, want.to_vec()));
        });
    }

    #[test]
    fn arrows_and_enter_walk_the_tree() {
        with("walk", |mut b, d| {
            assert_eq!(b.open(), Some(d.join("pics/2026-2")));
            assert_eq!(b.open(), None, "already opening");
            // Two columns, three folders: the last row is shorter.
            b.step(1, 0, 2);
            assert_eq!((b.selected, b.opening.is_none()), (Some(1), true), "moving on cancels opening");
            b.step(0, 1, 2);
            assert_eq!(b.selected, Some(2));
            b.step(0, 1, 2);
            b.step(1, 0, 2);
            assert_eq!(b.selected, Some(2));
            b.step(0, -1, 2);
            assert_eq!(b.selected, Some(0));
            b.step(0, -1, 2);
            assert_eq!(b.selected, None);
            assert_eq!(b.open(), Some(d.join("pics")), "nothing is chosen: the current folder");

            b.select(1);
            assert_eq!((b.open(), &b.dir), (None, &d.join("pics/2026-10 Карпаты")), "no photos: look inside");
            wait(&mut b);
            assert_eq!(b.note(), "no folders here");
            b.parent();
            wait(&mut b);
            assert_eq!(b.selected, Some(1), "the folder we came from");
        });
    }

    #[test]
    fn the_path_leads_to_every_level() {
        with("path", |mut b, d| {
            let path = b.path();
            let (name, dir) = path.last().unwrap();
            assert_eq!((name.as_str(), dir), ("pics", &d.join("pics")));
            assert_eq!(path[path.len() - 2].1, d);
            assert!(["/", "~"].contains(&path[0].0.as_str()));
            b.inside();
            wait(&mut b);
            b.go(d.to_path_buf());
            wait(&mut b);
            assert_eq!((names(&b), b.selected), (vec!["empty", "pics"], Some(1)), "two levels up at once");
            (0..99).for_each(|_| b.parent());
            assert_eq!((b.dir.as_path(), b.path().len()), (Path::new("/"), 1));
        });
    }
}
