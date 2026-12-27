//! Очередь воспроизведения и поиск звуков в папках.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use windows::Win32::UI::Shell::StrCmpLogicalW;
use windows::core::HSTRING;

pub const EXTS: [&str; 5] = ["mp3", "wav", "flac", "m4a", "ogg"];

pub struct Item {
    id: u32,
    pub path: PathBuf,
    pub name: String,
    pub duration: Option<f64>,
    pub asked: bool,
    pub broken: bool,
}

impl Item {
    fn new(path: PathBuf) -> Item {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = title(&path);
        Item { id: NEXT.fetch_add(1, Relaxed), path, name, duration: None, asked: false, broken: false }
    }
}

pub fn title(path: &Path) -> String {
    path.file_stem().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

#[derive(Default)]
pub struct Queue {
    pub items: Vec<Item>,
    pub cur: Option<usize>,
    /// Играющий файл убрали из списка, но он доигрывает: отсюда список продолжится.
    gap: Option<usize>,
    shuffle: bool,
    /// Случайный порядок: номера всех файлов вперемешку.
    order: Vec<u32>,
    /// `true` — список собрал человек; `false` — это просто соседи открытого файла по папке.
    pub explicit: bool,
}

impl Queue {
    pub fn replace(&mut self, paths: Vec<PathBuf>, explicit: bool) {
        self.items = paths.into_iter().map(Item::new).collect();
        self.set_cur(None);
        self.explicit = explicit;
        self.set_shuffle(self.shuffle);
    }

    pub fn set_cur(&mut self, cur: Option<usize>) {
        self.cur = cur;
        self.gap = None;
    }

    /// Человек сам выбрал файл: случайный порядок начинается с него заново.
    pub fn pick(&mut self, at: usize) {
        self.set_cur(Some(at));
        self.set_shuffle(self.shuffle);
    }

    /// Включает случайный порядок (текущий файл становится первым) или возвращает обычный.
    pub fn set_shuffle(&mut self, on: bool) {
        self.shuffle = on;
        self.order.clear();
        if on {
            self.order.extend(self.items.iter().map(|i| i.id));
            for i in (1..self.order.len()).rev() {
                self.order.swap(i, random(i + 1));
            }
            if let Some(id) = self.cur.map(|c| self.items[c].id) {
                let at = self.order.iter().position(|o| *o == id).unwrap();
                self.order.swap(0, at);
            }
        }
    }

    /// Подставляет соседей по папке вокруг уже играющего файла.
    pub fn surround(&mut self, paths: Vec<PathBuf>) {
        let Some(cur) = self.cur.take() else { return };
        let playing = self.items.swap_remove(cur);
        self.items = paths.into_iter().map(Item::new).collect();
        let at = self.items.iter().position(|i| same(&i.path, &playing.path));
        let at = at.unwrap_or_else(|| {
            self.items.insert(0, Item::new(playing.path.clone()));
            0
        });
        self.items[at] = playing;
        self.set_cur(Some(at));
        self.set_shuffle(self.shuffle);
    }

    /// Добавляет без повторов. Возвращает место первого добавленного.
    pub fn add(&mut self, paths: Vec<PathBuf>, keep_current: bool) -> Option<usize> {
        if !self.explicit {
            // Соседи по папке в собранный руками список не попадают — остаётся только то, что играет.
            let current = self.cur.take().filter(|_| keep_current).map(|i| self.items.swap_remove(i));
            self.set_cur(current.as_ref().map(|_| 0));
            self.items = current.into_iter().collect();
            self.explicit = true;
        }
        let first = self.items.len();
        let mut seen: HashSet<String> = self.items.iter().map(|i| key(&i.path)).collect();
        for path in paths {
            if seen.insert(key(&path)) {
                self.items.push(Item::new(path));
            }
        }
        self.set_shuffle(self.shuffle);
        (self.items.len() > first).then_some(first)
    }

    fn step(&self, forward: bool, wrap: bool) -> Option<usize> {
        let n = self.items.len();
        let go = |at: usize| match (forward, at) {
            (true, at) if at + 1 < n => Some(at + 1),
            (true, _) => wrap.then_some(0),
            (false, 0) => wrap.then(|| n - 1),
            (false, at) => Some(at - 1),
        };
        match self.cur {
            _ if n == 0 => None,
            Some(cur) if self.shuffle => {
                let at = self.order.iter().position(|o| *o == self.items[cur].id)?;
                self.items.iter().position(|i| Some(i.id) == go(at).map(|a| self.order[a]))
            }
            Some(cur) => go(cur),
            None => {
                let gap = self.gap?;
                match forward {
                    true if gap < n => Some(gap),
                    true => wrap.then_some(0),
                    false => gap.checked_sub(1).or(wrap.then(|| n - 1)),
                }
            }
        }
    }

    pub fn next(&self, wrap: bool) -> Option<usize> {
        self.step(true, wrap)
    }

    pub fn prev(&self, wrap: bool) -> Option<usize> {
        self.step(false, wrap)
    }

    pub fn find(&self, path: &Path) -> Option<usize> {
        let key = key(path);
        self.items.iter().position(|i| self::key(&i.path) == key)
    }

    /// Убирает строку. `true`, если это был текущий файл: место за ним запоминается для продолжения.
    pub fn remove(&mut self, at: usize) -> bool {
        let id = self.items.remove(at).id;
        self.order.retain(|o| *o != id);
        self.explicit = true;
        if let Some(gap) = self.gap.filter(|g| *g > at) {
            self.gap = Some(gap - 1);
        }
        match self.cur {
            Some(c) if c == at => {
                self.cur = None;
                self.gap = Some(at);
                true
            }
            Some(c) if c > at => {
                self.cur = Some(c - 1);
                false
            }
            _ => false,
        }
    }
}

pub fn random(below: usize) -> usize {
    // RandomState каждый раз получает от системы новое случайное начало.
    use std::hash::{BuildHasher, RandomState};
    (RandomState::new().hash_one(below) % below as u64) as usize
}

pub fn key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

fn same(a: &Path, b: &Path) -> bool {
    key(a) == key(b)
}

pub fn is_audio(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// Порядок как в Проводнике: «звук 2» раньше «звук 10».
pub fn sort(paths: &mut [PathBuf]) {
    paths.sort_by_cached_key(|p| Natural(HSTRING::from(p.as_path())));
}

#[derive(PartialEq, Eq)]
struct Natural(HSTRING);
impl Ord for Natural {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        unsafe { StrCmpLogicalW(&self.0, &other.0) }.cmp(&0)
    }
}
impl PartialOrd for Natural {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

pub fn siblings(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(dir) = path.parent() {
        scan(dir, false, &mut out);
    }
    sort(&mut out);
    out
}

/// Раскрывает папки (со вложенными) и оставляет только звуки.
pub fn expand(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for p in paths {
        if p.is_dir() {
            scan(&p, true, &mut out);
        } else if is_audio(&p) {
            out.push(p);
        }
    }
    sort(&mut out);
    out
}

fn scan(dir: &Path, deep: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        // file_type не раскрывает ссылки, поэтому зациклиться на них нельзя.
        match e.file_type() {
            Ok(t) if t.is_dir() && deep => scan(&e.path(), true, out),
            Ok(t) if !t.is_dir() && is_audio(&e.path()) => out.push(e.path()),
            _ => {}
        }
    }
}

/// Избранное хранится простым текстом: один путь на строку.
pub fn load(file: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.trim_start_matches('\u{feff}').lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect()
}

pub fn save<'a>(file: &Path, paths: impl Iterator<Item = &'a Path>) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text: String = paths.map(|p| format!("{}\n", p.display())).collect();
    // Через временный файл: сбой посреди записи не сотрёт прежний список.
    let temp = file.with_extension("tmp");
    std::fs::write(&temp, text)?;
    std::fs::rename(&temp, file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(|n| PathBuf::from(format!("C:\\z\\{n}"))).collect()
    }
    fn names(q: &Queue) -> Vec<&str> {
        q.items.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn explorer_order() {
        let mut p = paths(&["звук 10.wav", "звук 2.wav", "Звук 1.wav"]);
        sort(&mut p);
        assert_eq!(p, paths(&["Звук 1.wav", "звук 2.wav", "звук 10.wav"]));
    }

    #[test]
    fn neighbours_keep_current() {
        let mut q = Queue::default();
        q.replace(paths(&["B.wav"]), false);
        q.cur = Some(0);
        q.surround(paths(&["a.wav", "b.wav", "c.wav"]));
        assert_eq!((names(&q), q.cur, q.next(false), q.prev(false)), (vec!["a", "B", "c"], Some(1), Some(2), Some(0)));
    }

    #[test]
    fn adding_drops_neighbours_but_not_current() {
        let mut q = Queue::default();
        q.replace(paths(&["a.wav", "b.wav", "c.wav"]), false);
        q.cur = Some(1);
        assert_eq!(q.add(paths(&["x.wav", "B.WAV", "y.wav"]), true), Some(1));
        assert_eq!((names(&q), q.cur), (vec!["b", "x", "y"], Some(0)));
        assert_eq!(q.add(paths(&["x.wav"]), true), None);
        assert_eq!(q.items.len(), 3);
    }

    #[test]
    fn removing() {
        let mut q = Queue::default();
        q.replace(paths(&["a.wav", "b.wav", "c.wav"]), true);
        q.cur = Some(1);
        assert!(!q.remove(0));
        assert_eq!(q.cur, Some(0));
        assert!(q.remove(0));
        // Текущий убран, но доигрывает; дальше идёт тот, кто занял его место.
        assert_eq!((names(&q), q.cur, q.next(false), q.prev(false)), (vec!["c"], None, Some(0), None));
        q.set_cur(Some(0));
        assert!(q.remove(0));
        assert_eq!((q.cur, q.next(true)), (None, None));
    }

    #[test]
    fn repeat_wraps() {
        let mut q = Queue::default();
        q.replace(paths(&["a.wav", "b.wav"]), true);
        q.set_cur(Some(1));
        assert_eq!((q.next(false), q.next(true)), (None, Some(0)));
        q.set_cur(Some(0));
        assert_eq!((q.prev(false), q.prev(true)), (None, Some(1)));
    }

    #[test]
    fn shuffle_visits_everything_once() {
        let names: Vec<String> = (0..40).map(|i| format!("{i}.wav")).collect();
        let mut q = Queue::default();
        q.replace(names.iter().map(PathBuf::from).collect(), true);
        q.set_cur(Some(7));
        q.set_shuffle(true);
        let mut seen = vec![7];
        while let Some(n) = q.next(false) {
            let before = q.cur;
            q.set_cur(Some(n));
            assert_eq!(q.prev(false), before);
            seen.push(n);
        }
        assert_ne!(seen, (7..40).collect::<Vec<_>>());
        assert_eq!(q.next(true), Some(7));
        // Удаление и добавление порядок не ломают.
        q.remove(3);
        q.add(vec![PathBuf::from("новый.wav")], true);
        assert!(q.next(true).is_some());
        seen.sort();
        assert_eq!(seen, (0..40).collect::<Vec<_>>());
    }

    #[test]
    fn favorites_survive_restart() {
        let file = std::env::temp_dir().join(format!("graphite-fav-{}.txt", std::process::id()));
        let list = paths(&["Нашид 1.mp3", "звук.wav"]);
        save(&file, list.iter().map(|p| p.as_path())).unwrap();
        save(&file, list.iter().map(|p| p.as_path())).unwrap();
        assert_eq!(load(&file), list);
        std::fs::remove_file(&file).unwrap();
        assert!(load(&file).is_empty());
    }
}
