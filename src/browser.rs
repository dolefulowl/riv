//! Browsing folders: where we are, which folders are there, which one is chosen.
//! Knows nothing about the window, tiles.rs draws it.

use crate::loader::{is_image, natural};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

/// How many folders to look into for the cover of a folder without photos of its own.
const DEEP: usize = 60;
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
    /// A cover from the subfolders.
    Cover(usize, Vec<PathBuf>),
}

/// What to show: a folder and the chosen one in it.
#[derive(Debug, PartialEq)]
pub struct Place {
    dir: PathBuf,
    chosen: Option<String>,
}

impl Place {
    /// One level above the folder, with the folder chosen: its neighbors are around it.
    pub fn above(folder: &Path) -> Place {
        let folder = std::path::absolute(folder).unwrap_or(folder.to_path_buf());
        match (folder.parent(), folder.file_name()) {
            (Some(up), Some(name)) => {
                Place { dir: up.to_path_buf(), chosen: Some(name.to_string_lossy().into_owned()) }
            }
            _ => Place { dir: folder, chosen: None },
        }
    }

    /// The contents of a folder; if there is nothing to choose from, the folder itself among its neighbors.
    /// For a file, its folder.
    pub fn find(path: &Path) -> Option<Place> {
        // Also removes ".." from the path.
        let path = path.canonicalize().ok()?;
        if !path.is_dir() {
            return path.parent().map(Place::above);
        }
        if folders(&path).iter().any(|n| !n.starts_with('.')) {
            return Some(Place { dir: path, chosen: None });
        }
        Some(Place::above(&path))
    }
}

pub enum Pasted {
    Place(Place),
    /// Not a path: a part of a name to look for.
    Text(String),
    Missing,
}

/// Understands a path from a terminal and a link from a file manager.
pub fn pasted(text: &str) -> Pasted {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let line = ['"', '\''].iter().find_map(|&q| line.strip_prefix(q)?.strip_suffix(q)).unwrap_or(line);
    let path = if let Some(link) = line.strip_prefix("file://") {
        unescape(link)
    } else if line == "~" || line.starts_with("~/") {
        std::env::home_dir().unwrap_or_default().join(line[1..].trim_start_matches('/'))
    } else if line.starts_with('/') {
        PathBuf::from(line)
    } else if line.is_empty() {
        return Pasted::Missing;
    } else {
        return Pasted::Text(line.to_string());
    };
    Place::find(&path).map_or(Pasted::Missing, Pasted::Place)
}

/// "%20" and the like in a link.
fn unescape(link: &str) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    let (b, mut out, mut i) = (link.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        let code = (b[i] == b'%')
            .then(|| link.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .flatten();
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 3 } else { 1 };
    }
    std::ffi::OsString::from_vec(out).into()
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
    pub note: &'static str,
    /// The whole path is selected: it can be copied, erased or typed over.
    pub marked: bool,
    /// The text typed in place of the path. Choosing a folder in any other way cancels it.
    pub edit: Option<String>,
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

/// The photos of a folder and its visible subfolders, both in the order of names. Links are not followed.
fn read(dir: &Path) -> Option<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut photos, mut dirs) = (Vec::new(), Vec::new());
    for e in fs::read_dir(dir).ok()?.flatten() {
        let path = e.path();
        match e.file_type() {
            Ok(t) if t.is_dir() => {
                if !e.file_name().as_encoded_bytes().starts_with(b".") {
                    dirs.push(path);
                }
            }
            Ok(_) if is_image(&path) => photos.push(path),
            _ => {}
        }
    }
    for v in [&mut photos, &mut dirs] {
        v.sort_by_cached_key(|p| natural(&p.file_name().unwrap_or_default().to_string_lossy()));
    }
    Some((photos, dirs))
}

/// Four photos spread evenly over the folder, or a single one if there are fewer than four.
fn spread(photos: &[PathBuf]) -> Vec<PathBuf> {
    let n = if photos.len() < 4 { 1 } else { 4 };
    (0..n).filter_map(|k| photos.get(k * photos.len() / n).cloned()).collect()
}

fn count(dir: &Path) -> Option<(usize, Vec<PathBuf>)> {
    let (photos, _) = read(dir)?;
    Some((photos.len(), spread(&photos)))
}

/// A cover from the nearest subfolders with photos, one photo from each while there are enough of them.
fn deep_cover(dir: &Path) -> Vec<PathBuf> {
    let mut queue = VecDeque::from([dir.to_path_buf()]);
    let mut found: Vec<Vec<PathBuf>> = Vec::new();
    for _ in 0..DEEP {
        let Some(d) = queue.pop_front() else { break };
        let Some((photos, dirs)) = read(&d) else { continue };
        queue.extend(dirs);
        if !photos.is_empty() {
            found.push(spread(&photos));
        }
        if found.len() == 4 {
            break;
        }
    }
    let mut v: Vec<PathBuf> = (0..4).flat_map(|k| found.iter().filter_map(move |f| f.get(k).cloned())).collect();
    v.truncate(if v.len() < 4 { 1 } else { 4 });
    v
}

fn search(dir: PathBuf, tx: Sender<Found>, wake: Arc<dyn Fn() + Send + Sync>) {
    let names = folders(&dir);
    if tx.send(Found::Folders(names.clone())).is_err() {
        return;
    }
    wake();
    let mut empty = Vec::new();
    for (i, n) in names.iter().enumerate() {
        let found = count(&dir.join(n));
        if found.as_ref().is_some_and(|f| f.0 == 0) {
            empty.push(i);
        }
        // The browser has moved on or was closed.
        if tx.send(Found::Photos(i, found)).is_err() {
            return;
        }
        wake();
    }
    // Later, as it reads many more folders.
    for i in empty {
        let cover = deep_cover(&dir.join(&names[i]));
        if tx.send(Found::Cover(i, cover)).is_err() {
            return;
        }
        wake();
    }
}

impl Browser {
    pub fn new(place: Place, wake: Arc<dyn Fn() + Send + Sync>) -> Browser {
        let mut b = Browser {
            dir: PathBuf::new(),
            filter: String::new(),
            folders: Vec::new(),
            shown: Vec::new(),
            selected: None,
            listed: false,
            came_from: None,
            note: "",
            marked: false,
            edit: None,
            opening: None,
            found: channel().1,
            wake,
        };
        b.go(place);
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
            Found::Cover(i, covers) => self.folders[i].covers = covers,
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
        self.marked = false;
        self.edit = None;
        self.opening = None;
    }

    pub fn mark(&mut self) {
        self.note = "";
        self.opening = None;
        self.marked = true;
    }

    /// Esc: drops the selection and the typed path. false: there was nothing to drop.
    pub fn cancel(&mut self) -> bool {
        let editing = self.marked || self.edit.is_some();
        if editing {
            self.touch();
        }
        editing
    }

    /// The text to type a path into. The selected one is replaced. None: the path is not being edited.
    fn editor(&mut self) -> Option<&mut String> {
        self.note = "";
        if std::mem::take(&mut self.marked) {
            self.edit = Some(String::new());
            self.filter.clear();
            self.apply();
        }
        self.edit.as_mut()
    }

    pub fn insert(&mut self, s: &str) {
        let s = s.chars().filter(|c| !c.is_control());
        // A key without a text, such as Ctrl, must not erase the selection.
        if s.clone().next().is_none() {
            return;
        }
        if let Some(text) = self.editor() {
            return text.extend(s);
        }
        self.touch();
        self.filter.extend(s);
        self.came_from = None;
        self.apply();
    }

    /// Erases the selected path, or a character; when there is nothing to erase, goes one level up.
    pub fn backspace(&mut self) {
        let marked = self.marked;
        if let Some(text) = self.editor() {
            if !marked {
                text.pop();
            }
            return;
        }
        if self.filter.pop().is_none() {
            return self.parent();
        }
        self.touch();
        self.apply();
    }

    /// Delete: erases the selected path.
    pub fn erase(&mut self) {
        if self.marked {
            self.backspace();
        }
    }

    /// What Ctrl+C takes: the full path, or the text typed in its place.
    pub fn copied(&self) -> PathBuf {
        self.edit.as_ref().map_or(self.dir.clone(), PathBuf::from)
    }

    /// Enter after typing a path.
    pub fn go_typed(&mut self) {
        let text = self.edit.clone().unwrap_or_default();
        if text.trim().is_empty() {
            return self.touch();
        }
        let place = match pasted(&text) {
            Pasted::Place(place) => Some(place),
            // Relative to the current folder.
            Pasted::Text(s) => Place::find(&self.dir.join(s)),
            Pasted::Missing => None,
        };
        match place {
            Some(place) => self.go(place),
            None => self.note = "no such folder",
        }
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

    pub fn go(&mut self, place: Place) {
        self.touch();
        self.filter.clear();
        (self.dir, self.came_from) = (place.dir, place.chosen);
        self.list();
    }

    /// Goes to a level of the path. The way back down is chosen.
    pub fn climb(&mut self, dir: PathBuf) {
        let below = self.dir.strip_prefix(&dir).ok().and_then(|rest| rest.iter().next());
        let chosen = below.map(|n| n.to_string_lossy().into_owned());
        self.go(Place { dir, chosen });
    }

    /// The text from the clipboard and what it means.
    pub fn paste(&mut self, text: &str, p: Pasted) {
        let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
        // In the middle of typing it is just a part of the path.
        if !self.marked && self.edit.as_ref().is_some_and(|t| !t.is_empty()) {
            return self.insert(line);
        }
        match p {
            Pasted::Place(place) => self.go(place),
            Pasted::Text(s) => self.insert(&s),
            Pasted::Missing if line.is_empty() => self.note = "nothing to paste",
            Pasted::Missing => {
                // The path stays in the line, so that a mistake can be corrected.
                self.mark();
                self.insert(line);
                self.note = "no such folder";
            }
        }
    }

    /// Looks inside the selected folder, or the first one.
    pub fn inside(&mut self) {
        if let Some(&i) = self.shown.get(self.selected.unwrap_or(0)) {
            self.go(Place { dir: self.dir.join(&self.folders[i].name), chosen: None });
        }
    }

    pub fn parent(&mut self) {
        if let Some(up) = self.dir.parent() {
            self.climb(up.to_path_buf());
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
        let mut b = Browser::new(Place::above(&d.join("pics/2026-2")), Arc::new(|| ()));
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
    fn a_folder_of_folders_gets_a_cover_from_them() {
        with("deep", |mut b, d| {
            let photo = |f: &str| {
                fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
                fs::write(d.join(f), "").unwrap();
                d.join(f)
            };
            b.parent();
            wait(&mut b);
            assert_eq!(b.folder(1).photos, Some(0));
            assert_eq!(b.folder(1).covers, [d.join("pics/2026-2/1.jpg")], "fewer than four: a single one");
            assert!(b.folder(0).covers.is_empty());

            let all = ["a/1.jpg", "b/x/1.jpg", "c/1.jpg", "d/1.jpg", "e/1.jpg"].map(|f| photo(&format!("empty/{f}")));
            photo("empty/.trash/1.jpg");
            photo("empty/a/2.jpg");
            let near = [0, 2, 3, 4].map(|i| all[i].clone());
            assert_eq!(deep_cover(&d.join("empty")), near, "one from each, the nearest levels first");
        });
    }

    #[test]
    fn a_pasted_path_leads_to_its_folder() {
        with("paste", |mut b, d| {
            // The temporary folder may itself be a link.
            let d = d.canonicalize().unwrap();
            let above = |f: &str| Some(Place::above(&d.join(f)));
            let place = |s: String| match pasted(&s) {
                Pasted::Place(p) => Some(p),
                _ => None,
            };
            let p = d.display();
            assert_eq!(place(format!("{p}/pics\n")), Some(Place { dir: d.join("pics"), chosen: None }));
            assert_eq!(place(format!("'{p}/pics/2026-2/'")), above("pics/2026-2"), "nothing inside to choose from");
            assert_eq!(place(format!("{p}/pics/2026-2/1.jpg")), above("pics/2026-2"), "a photo");
            assert_eq!(place(format!("{p}/empty/../pics/Old 2026-1")), above("pics/Old 2026-1"));
            let link = format!("file://{p}/pics/2026-10%20%D0%9A%D0%B0%D1%80%D0%BF%D0%B0%D1%82%D1%8B\r\n");
            assert_eq!(place(link), above("pics/2026-10 Карпаты"));
            assert_eq!(unescape("/100%/%zz%"), Path::new("/100%/%zz%"));
            assert!(matches!(pasted("/no/such/folder"), Pasted::Missing) && matches!(pasted(" \n"), Pasted::Missing));

            let paste = |b: &mut Browser, s: &str| b.paste(s, pasted(s));
            paste(&mut b, "old");
            assert_eq!(names(&b), ["Old 2026-1"], "not a path: a part of a name");
            paste(&mut b, &format!("{p}/empty"));
            wait(&mut b);
            assert_eq!((names(&b), b.selected, b.filter.as_str()), (vec!["empty", "pics"], Some(0), ""));
            paste(&mut b, "");
            assert_eq!((b.note(), &b.edit), ("nothing to paste", &None));
            paste(&mut b, "/no/such/folder\n");
            assert_eq!((b.note(), b.edit.as_deref()), ("no such folder", Some("/no/such/folder")));
            assert_eq!(b.dir, d, "still in the same place");

            // Select all and paste over.
            b.mark();
            paste(&mut b, &format!("{p}/pics"));
            wait(&mut b);
            assert_eq!((&b.dir, b.marked, &b.edit), (&d.join("pics"), false, &None));
        });
    }

    #[test]
    fn the_path_can_be_erased_and_typed() {
        with("edit", |mut b, d| {
            let d = d.canonicalize().unwrap();
            b.insert("old");
            b.mark();
            b.insert("");
            assert!(b.marked, "a key without a text keeps the selection");
            assert_eq!(b.copied(), b.dir);
            b.backspace();
            assert_eq!((b.edit.as_deref(), b.filter.as_str(), b.len()), (Some(""), "", 3));
            b.backspace();
            assert_eq!((b.edit.as_deref(), b.dir.ends_with("pics")), (Some(""), true), "does not go up");
            b.insert(&format!("{}/emptyy", d.display()));
            b.go_typed();
            assert_eq!(b.note(), "no such folder");
            b.backspace();
            b.paste("/", pasted("/"));
            assert_eq!(b.edit, Some(format!("{}/empty/", d.display())), "pasted into the typed text");
            b.go_typed();
            wait(&mut b);
            assert_eq!((&b.dir, b.selected, &b.edit), (&d, Some(0), &None));

            b.mark();
            b.insert("pics");
            assert_eq!(b.edit.as_deref(), Some("pics"), "typed over the selected path");
            b.go_typed();
            wait(&mut b);
            assert_eq!(b.dir, d.join("pics"), "relative to the current folder");

            b.mark();
            b.erase();
            b.erase();
            assert!(b.cancel() && !b.cancel());
            assert_eq!((&b.dir, &b.edit), (&d.join("pics"), &None));
            b.mark();
            b.erase();
            b.step(1, 0, 2);
            assert_eq!(b.edit, None, "choosing a folder brings the path back");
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
            b.climb(d.to_path_buf());
            wait(&mut b);
            assert_eq!((names(&b), b.selected), (vec!["empty", "pics"], Some(1)), "two levels up at once");
            (0..99).for_each(|_| b.parent());
            assert_eq!((b.dir.as_path(), b.path().len()), (Path::new("/"), 1));
        });
    }
}
