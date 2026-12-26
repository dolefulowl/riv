//! The ":" prompt: a path to type and the folders that match it. Knows nothing about the window,
//! tiles.rs draws it.

use crate::loader::{is_image, natural};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// A normal disk answers within this time, so the list does not blink. A sleeping one is not waited for.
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

pub struct Prompt {
    pub input: String,
    /// Relative paths start here.
    base: PathBuf,
    home: PathBuf,
    /// The folder whose contents are listed.
    dir: PathBuf,
    folders: Vec<Folder>,
    /// Indices of the folders that match the input, the best first.
    shown: Vec<usize>,
    /// Position in `shown`. None: the typed folder itself.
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
            listed: false,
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
        self.listed = false;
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
                self.folders = names.into_iter().map(|name| Folder { name, ..Default::default() }).collect();
                self.listed = true;
                self.filter();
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

    /// Moves over the tiles. Back from the first row is the typed folder itself.
    pub fn step(&mut self, dx: i32, dy: i32, cols: usize) {
        self.note = "";
        self.opening = None;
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
        self.note = "";
        self.opening = None;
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
            assert_eq!(p.folder(0).photos, Some(2));
            assert_eq!(p.folder(0).covers, [d.join("pics/2026-2/1.jpg")]);
            p.insert("2026-1");
            assert_eq!(names(&p), ["2026-10 Карпаты", "Old 2026-1"], "names that begin with it go first");
            fs::write(d.join("pics/2026-10 Карпаты/1.jpg"), "").unwrap();
            p.erase_part();
            p.parent();
            p.inside();
            p.insert("2026-1");
            wait(&mut p);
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
    fn arrows_walk_the_tree() {
        with("walk", |mut p, d| {
            wait(&mut p);
            assert_eq!(p.open(), Some(d.join("pics")), "nothing is selected: the typed folder itself");
            p.step(0, 1, 2);
            assert!(p.opening.is_none(), "moving on cancels opening");
            assert_eq!(p.open(), Some(d.join("pics/2026-2")));
            // Two columns, three folders: the last row is shorter.
            p.step(1, 0, 2);
            assert_eq!(p.selected, Some(1));
            p.step(0, 1, 2);
            assert_eq!(p.selected, Some(2));
            p.step(0, 1, 2);
            p.step(1, 0, 2);
            assert_eq!(p.selected, Some(2));
            p.step(0, -1, 2);
            assert_eq!(p.selected, Some(0));
            p.step(0, -1, 2);
            assert_eq!(p.selected, None);

            p.select(1);
            assert_eq!((p.open(), p.input.as_str()), (None, "~/pics/2026-10 Карпаты/"), "no photos: look inside");
            wait(&mut p);
            assert_eq!(p.note(), "no folders here");
            p.parent();
            wait(&mut p);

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
            p.insert("/pics/2026-2");
            wait(&mut p);
            assert_eq!(p.open(), Some(d.join("pics/2026-2")));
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
