//! Choosing files in the app: browse, filter, or drop them on the window.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub struct Entry {
    pub name: String,
    pub path: PathBuf,
    pub folder: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Want {
    Anything,
    /// Phones cannot take folders.
    Files,
    /// One folder, to save in.
    Folder,
}

pub struct Picker {
    pub want: Want,
    pub to: String,
    /// Nothing means the list of drives.
    pub dir: Option<PathBuf>,
    all: Vec<Entry>,
    /// Positions in `all` that match the filter.
    shown: Vec<usize>,
    pub row: usize,
    /// Also takes full paths, which is what a terminal types when files are dropped on it.
    pub text: String,
    pub chosen: Vec<PathBuf>,
    pub newest: bool,
    pub problem: Option<String>,
    /// Characters since the last pause. A drop types many at once.
    burst: usize,
}

pub const HERE: &str = "Save in this folder";

const NO_FOLDERS: &str = "Phones cannot take folders. Open it and choose the files";

pub enum Pick {
    Nothing,
    Back,
    Send(Vec<PathBuf>),
}

/// Paths typed or dropped as text, if all of them exist.
pub fn paths(text: &str) -> Option<Vec<PathBuf>> {
    let there = |t: &str| {
        let p = PathBuf::from(t);
        (p.is_absolute() && p.file_name().is_some() && p.exists()).then_some(p)
    };
    let text = text.trim();
    if let Some(p) = there(text.trim_matches('"')) {
        return Some(vec![p]);
    }
    let (mut all, mut one, mut quoted) = (vec![], String::new(), false);
    for c in text.chars().chain([' ']) {
        match c {
            '"' => quoted = !quoted,
            ' ' if !quoted => {
                if !one.is_empty() {
                    all.push(there(&std::mem::take(&mut one))?);
                }
            }
            c => one.push(c),
        }
    }
    (!all.is_empty() && !quoted).then_some(all)
}

pub fn is_path(text: &str) -> bool {
    text.starts_with('"') || text.starts_with(r"\\") || text.chars().nth(1) == Some(':')
}

fn hidden(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // 2: hidden, 4: system.
    m.file_attributes() & 6 != 0
}

fn read(dir: Option<&Path>) -> std::io::Result<Vec<Entry>> {
    let Some(dir) = dir else {
        let drives = ('A'..='Z').map(|c| format!("{c}:\\")).filter(|d| Path::new(d).exists());
        return Ok(drives.map(|d| Entry { path: PathBuf::from(&d), name: d, folder: true, size: 0, modified: None }).collect());
    };
    let entry = |e: std::fs::DirEntry| {
        let m = e.metadata().ok()?;
        let link = m.file_type().is_symlink();
        let name = e.file_name().into_string().ok()?;
        (!hidden(&m) && !link).then(|| Entry { name, path: e.path(), folder: m.is_dir(), size: m.len(), modified: m.modified().ok() })
    };
    Ok(std::fs::read_dir(dir)?.flatten().filter_map(entry).collect())
}

impl Picker {
    pub fn new(to: &str, want: Want, dir: Option<PathBuf>) -> Picker {
        let mut p = Picker {
            want,
            to: to.into(),
            dir: None,
            all: vec![],
            shown: vec![],
            row: 0,
            text: String::new(),
            chosen: vec![],
            newest: false,
            problem: None,
            burst: 0,
        };
        p.open(dir);
        p
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = &Entry> {
        self.shown.iter().map(|&i| &self.all[i])
    }

    pub fn current(&self) -> Option<&Entry> {
        self.shown.get(self.row).map(|&i| &self.all[i])
    }

    pub fn is_chosen(&self, e: &Entry) -> bool {
        self.chosen.contains(&e.path)
    }

    fn open(&mut self, dir: Option<PathBuf>) {
        match read(dir.as_deref()) {
            Ok(mut all) => {
                if self.want == Want::Folder {
                    all.retain(|e| e.folder);
                    // The first row is the folder itself.
                    all.extend(dir.clone().map(|path| Entry { name: HERE.into(), path, folder: true, size: 0, modified: None }));
                }
                (self.all, self.dir, self.problem) = (all, dir, None);
                self.text.clear();
                self.row = 0;
                self.arrange();
            }
            Err(e) => self.problem = Some(format!("Cannot open this folder: {e}")),
        }
    }

    fn up(&mut self) {
        let Some(from) = self.dir.clone() else { return };
        self.open(from.parent().map(Path::to_path_buf));
        let row = self.entries().position(|e| e.path == from);
        self.row = row.unwrap_or(0);
    }

    /// Sorts and filters.
    fn arrange(&mut self) {
        let newest = self.newest;
        self.all.sort_by_cached_key(|e| {
            let time = std::cmp::Reverse(e.modified.filter(|_| newest));
            (e.name != HERE, !newest && !e.folder, time, e.name.to_lowercase())
        });
        let wanted = self.text.to_lowercase();
        let words: Vec<&str> = if is_path(&self.text) { vec![] } else { wanted.split_whitespace().collect() };
        let fits = |e: &Entry| {
            let name = e.name.to_lowercase();
            words.iter().all(|w| name.contains(w))
        };
        self.shown = (0..self.all.len()).filter(|&i| fits(&self.all[i])).collect();
        self.row = self.row.min(self.shown.len().saturating_sub(1));
    }

    fn typed(&mut self) {
        self.row = 0;
        self.problem = None;
        self.arrange();
    }

    fn add(&mut self, list: Vec<PathBuf>) {
        if self.want == Want::Files && list.iter().any(|p| p.is_dir()) {
            self.text.clear();
            self.arrange();
            self.problem = Some(NO_FOLDERS.into());
            return;
        }
        for p in list {
            if !self.chosen.contains(&p) {
                self.chosen.push(p);
            }
        }
        self.text.clear();
        self.arrange();
    }

    /// Called when no key came for a moment. Dropped files are added without pressing Enter.
    pub fn pause(&mut self) {
        if std::mem::take(&mut self.burst) > 3
            && self.want != Want::Folder
            && is_path(&self.text)
            && let Some(list) = paths(&self.text)
        {
            self.add(list);
        }
    }

    pub fn paste(&mut self, text: &str) {
        self.text.push_str(text.trim());
        self.burst = 4;
        self.typed();
    }

    pub fn key(&mut self, k: KeyEvent, page: usize) -> Pick {
        let last = self.shown.len().saturating_sub(1);
        let control = k.modifiers.contains(KeyModifiers::CONTROL) && !k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            KeyCode::Up => self.row = if self.row == 0 { last } else { self.row - 1 },
            KeyCode::Down => self.row = if self.row >= last { 0 } else { self.row + 1 },
            KeyCode::PageUp => self.row = self.row.saturating_sub(page),
            KeyCode::PageDown => self.row = (self.row + page).min(last),
            KeyCode::Home => self.row = 0,
            KeyCode::End => self.row = last,
            KeyCode::Right => {
                let typed = is_path(&self.text).then(|| PathBuf::from(self.text.trim().trim_matches('"'))).filter(|p| p.is_dir());
                if let Some(dir) = typed.or_else(|| self.current().filter(|e| e.folder).map(|e| e.path.clone())) {
                    self.open(Some(dir));
                }
            }
            KeyCode::Left => self.up(),
            KeyCode::Tab => {
                self.newest = !self.newest;
                self.typed();
            }
            KeyCode::Backspace if self.text.is_empty() => self.up(),
            KeyCode::Backspace => {
                self.text.pop();
                self.typed();
            }
            KeyCode::Esc if !self.text.is_empty() => {
                self.text.clear();
                self.typed();
            }
            KeyCode::Esc if !self.chosen.is_empty() => self.chosen.clear(),
            KeyCode::Esc => return Pick::Back,
            KeyCode::Char('a') if control && self.dir.is_some() && self.want != Want::Folder => {
                let files = self.want == Want::Files;
                let all: Vec<PathBuf> = self.entries().filter(|e| !files || !e.folder).map(|e| e.path.clone()).collect();
                if all.iter().all(|p| self.chosen.contains(p)) {
                    self.chosen.retain(|p| !all.contains(p));
                } else {
                    all.into_iter().for_each(|p| {
                        if !self.chosen.contains(&p) {
                            self.chosen.push(p)
                        }
                    });
                }
            }
            KeyCode::Char(_) if control => {}
            KeyCode::Char(' ') if !is_path(&self.text) && self.want == Want::Files && self.current().is_some_and(|e| e.folder) => {
                self.problem = Some(NO_FOLDERS.into());
            }
            KeyCode::Char(' ') if !is_path(&self.text) && self.want != Want::Folder => {
                // A whole drive cannot be sent.
                if let Some(path) = self.current().map(|e| e.path.clone()).filter(|_| self.dir.is_some()) {
                    match self.chosen.iter().position(|p| *p == path) {
                        Some(i) => drop(self.chosen.remove(i)),
                        None => self.chosen.push(path),
                    }
                    self.row = (self.row + 1).min(last);
                }
            }
            // Nothing to select, and a filter does not start with a space.
            KeyCode::Char(' ') if self.text.is_empty() => {}
            KeyCode::Char(c) => {
                self.text.push(c);
                self.burst += 1;
                self.typed();
            }
            KeyCode::Enter if self.want == Want::Folder && is_path(&self.text) => {
                match Some(PathBuf::from(self.text.trim().trim_matches('"'))).filter(|p| p.is_dir()) {
                    Some(dir) => self.open(Some(dir)),
                    None => self.problem = Some("There is no folder at that path".into()),
                }
            }
            KeyCode::Enter if is_path(&self.text) => match paths(&self.text) {
                Some(list) => self.add(list),
                None => self.problem = Some("Nothing was found at that path".into()),
            },
            KeyCode::Enter if !self.chosen.is_empty() => return Pick::Send(self.chosen.clone()),
            KeyCode::Enter => {
                return match self.current() {
                    Some(e) if self.dir.is_some() && (self.want == Want::Anything || !e.folder || e.name == HERE) => {
                        Pick::Send(vec![e.path.clone()])
                    }
                    Some(e) => {
                        let dir = e.path.clone();
                        self.open(Some(dir));
                        Pick::Nothing
                    }
                    None => Pick::Nothing,
                };
            }
            _ => {}
        }
        Pick::Nothing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("videos/old")).unwrap();
        for f in ["b.txt", "A photo.jpg", "videos/clip.mp4"] {
            std::fs::write(dir.path().join(f), "1").unwrap();
        }
        dir
    }

    fn press(p: &mut Picker, code: KeyCode) -> Pick {
        p.key(KeyEvent::new(code, KeyModifiers::NONE), 10)
    }

    fn write(p: &mut Picker, text: &str) {
        text.chars().for_each(|c| drop(press(p, KeyCode::Char(c))));
    }

    fn names(p: &Picker) -> Vec<&str> {
        p.entries().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn browse_filter_and_choose() {
        let dir = folder();
        let mut p = Picker::new("laptop", Want::Anything, Some(dir.path().into()));
        assert_eq!(names(&p), ["videos", "A photo.jpg", "b.txt"]);
        press(&mut p, KeyCode::Right);
        assert_eq!(names(&p), ["old", "clip.mp4"]);
        press(&mut p, KeyCode::Down);
        press(&mut p, KeyCode::Char(' '));
        press(&mut p, KeyCode::Left);
        // The folder it came from is selected, and what was chosen stays.
        assert_eq!((p.current().unwrap().name.as_str(), p.chosen.len()), ("videos", 1));
        write(&mut p, "PHO");
        assert_eq!(names(&p), ["A photo.jpg"]);
        press(&mut p, KeyCode::Char(' '));
        let Pick::Send(list) = press(&mut p, KeyCode::Enter) else { panic!() };
        assert_eq!(list, [dir.path().join("videos").join("clip.mp4"), dir.path().join("A photo.jpg")]);
        // Escape undoes one thing at a time.
        press(&mut p, KeyCode::Esc);
        assert_eq!((names(&p).len(), p.chosen.len()), (3, 2));
        press(&mut p, KeyCode::Esc);
        assert!(p.chosen.is_empty() && matches!(press(&mut p, KeyCode::Esc), Pick::Back));
    }

    #[test]
    fn enter_sends_what_is_selected() {
        let dir = folder();
        let mut p = Picker::new("laptop", Want::Anything, Some(dir.path().into()));
        assert!(matches!(press(&mut p, KeyCode::Enter), Pick::Send(l) if l == [dir.path().join("videos")]));
        write(&mut p, "nothing like this");
        assert!(matches!(press(&mut p, KeyCode::Enter), Pick::Nothing));
    }

    #[test]
    fn dropped_files_are_added() {
        let dir = folder();
        let mut p = Picker::new("laptop", Want::Anything, None);
        let (a, b) = (dir.path().join("A photo.jpg"), dir.path().join("b.txt"));
        write(&mut p, &format!("\"{}\" {}", a.display(), b.display()));
        p.pause();
        assert_eq!((p.chosen.clone(), p.text.as_str()), (vec![a, b], ""));
        // Something missing adds nothing, and says so.
        write(&mut p, &dir.path().join("missing").display().to_string());
        p.pause();
        press(&mut p, KeyCode::Enter);
        assert!(p.chosen.len() == 2 && p.problem.is_some());
    }

    #[test]
    fn a_whole_drive_is_opened_instead_of_sent() {
        let mut p = Picker::new("laptop", Want::Anything, None);
        press(&mut p, KeyCode::Char(' '));
        assert!(p.chosen.is_empty() && paths("C:\\").is_none());
        assert!(matches!(press(&mut p, KeyCode::Enter), Pick::Nothing) && p.dir.is_some());
        press(&mut p, KeyCode::Left);
        assert!(p.dir.is_none());
    }

    #[test]
    fn choosing_a_folder_to_save_in() {
        let dir = folder();
        let mut p = Picker::new("", Want::Folder, Some(dir.path().into()));
        assert_eq!(names(&p), [HERE, "videos"]);
        press(&mut p, KeyCode::Down);
        assert!(matches!(press(&mut p, KeyCode::Char(' ')), Pick::Nothing) && p.chosen.is_empty());
        assert!(matches!(press(&mut p, KeyCode::Enter), Pick::Nothing));
        assert_eq!(names(&p), [HERE, "old"]);
        assert!(matches!(press(&mut p, KeyCode::Enter), Pick::Send(l) if l == [dir.path().join("videos")]));
        write(&mut p, &dir.path().join("videos").join("old").display().to_string());
        p.pause();
        press(&mut p, KeyCode::Enter);
        assert_eq!(p.dir, Some(dir.path().join("videos").join("old")));
    }

    #[test]
    fn phones_take_files_only() {
        let dir = folder();
        let mut p = Picker::new("iPhone", Want::Files, Some(dir.path().into()));
        press(&mut p, KeyCode::Char(' '));
        assert!(p.chosen.is_empty() && p.problem.is_some());
        p.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), 10);
        assert_eq!(p.chosen.len(), 2);
        p.chosen.clear();
        // Enter opens a folder.
        assert!(matches!(press(&mut p, KeyCode::Enter), Pick::Nothing));
        assert_eq!(names(&p), ["old", "clip.mp4"]);
        write(&mut p, &dir.path().join("videos").display().to_string());
        p.pause();
        assert!(p.chosen.is_empty() && p.problem.is_some());
    }
}
