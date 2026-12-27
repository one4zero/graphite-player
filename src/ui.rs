//! Окно: плашка с управлением, которая разворачивается вниз в плейлист. Рисуется через Direct2D.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

use crate::audio::{Cmd, Engine, State, Status, WM_AUDIO};
use crate::list::{self, Queue};
use crate::media::{Button, Media, WM_MEDIA};
use crate::shell::{self, Mode, WM_OPEN};
use crate::{decode, trace};

const WM_SCAN: u32 = WM_APP + 3;
const WM_LENGTH: u32 = WM_APP + 4;
const WM_TRAY: u32 = WM_APP + 5;
/// Файл остался на диске (почему — Windows уже объяснила сама): вернуть в список. wparam — был ли он в избранном, lparam — `Box<PathBuf>`.
const WM_KEPT: u32 = WM_APP + 7;
/// Только в тестовом профиле: сохранить кадр в файл GRAPHITE_SHOT. lparam — где стоит указатель.
const WM_SHOT: u32 = WM_APP + 50;
const TICK: usize = 1;
const PANEL: usize = 2;

// Размеры в точках, не зависящих от масштаба экрана.
const HEAD: f32 = 88.0;
/// Полоса с разделами и режимами.
const BAR: f32 = 42.0;
/// Верх списка.
const TOP: f32 = HEAD + BAR;
const FOOT: f32 = 44.0;
const ROW: f32 = 32.0;
const WIDTH: f32 = 460.0;
const FULL: f32 = 480.0;
const MIN_W: f32 = 380.0;
const MIN_H: f32 = 300.0;
const LEFT: f32 = 148.0;
const PAD: f32 = 16.0;

// Нейтральный графит: у всех оттенков R = G = B.
const BG: u32 = 0x1c1c1c;
const LINE: u32 = 0x2c2c2c;
const HOVER: u32 = 0x272727;
const ACTIVE: u32 = 0x333333;
const PRESSED: u32 = 0x3d3d3d;
const RAIL: u32 = 0x414141;
const TEXT: u32 = 0xebebeb;
const DIM: u32 = 0x9c9c9c;
const OFF: u32 = 0x565656;

// Segoe Fluent Icons.
const I_PLAY: &str = "\u{F5B0}";
const I_PAUSE: &str = "\u{F8AE}";
const I_PREV: &str = "\u{F8AC}";
const I_NEXT: &str = "\u{F8AD}";
const I_LIST: &str = "\u{E8FD}";
const I_MIN: &str = "\u{E921}";
const I_CLOSE: &str = "\u{E8BB}";
const I_VOLUME: &str = "\u{E767}";
const I_MUTE: &str = "\u{E74F}";
const I_FILE: &str = "\u{E8E5}";
const I_FOLDER: &str = "\u{E8B7}";
const I_CLEAR: &str = "\u{E74D}";
const I_STAR: &str = "\u{E734}";
const I_STARRED: &str = "\u{E735}";
const I_SHUFFLE: &str = "\u{E8B1}";
const I_REPEAT: &str = "\u{E8EE}";
const I_REPEAT_ONE: &str = "\u{E8ED}";
const I_PIN: &str = "\u{E718}";

/// Разделы: собранный плейлист (или соседи по папке) и избранное со всего компьютера.
const MAIN: usize = 0;
const FAV: usize = 1;

const SPEEDS: [f32; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];

#[derive(Clone, Copy, PartialEq, Debug)]
enum Repeat {
    Off,
    All,
    One,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    None,
    Prev,
    Play,
    Next,
    Seek,
    Mute,
    Volume,
    List,
    Min,
    Close,
    Star,
    Tab(usize),
    Speed,
    Repeat,
    Shuffle,
    Pin,
    Row(usize),
    StarRow(usize),
    Remove(usize),
    Scroll,
    Files,
    Folder,
    Clear,
}

/// Действия, во время которых Windows сама вызывает наше окно: выполняются, когда `App` уже свободен.
enum Effect {
    Show,
    Hide,
    Fit,
    Minimize,
    PickFiles,
    PickFolder,
    Menu,
    SpeedMenu,
    /// Меню файла: путь и строка списка, если щёлкнули по ней.
    FileMenu(PathBuf, Option<usize>),
    Delete(PathBuf),
    Pin,
    Alert(String),
    Quit,
}

#[derive(Clone, Copy, PartialEq)]
enum Scan {
    Siblings,
    Replace,
    Add,
    Favorite,
}

/// Как дошли до файла.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    /// Выбрал человек.
    Picked,
    /// Кнопка «следующий» или «предыдущий».
    Stepped,
    /// Закончился предыдущий. Ошибка в таком файле не останавливает список.
    Auto,
}

struct Found {
    scan: Scan,
    paths: Vec<PathBuf>,
}

struct App {
    hwnd: HWND,
    engine: Engine,
    lists: [Queue; 2],
    /// Раздел, из которого играем, и раздел, который показан.
    src: usize,
    view: usize,
    /// Играющий файл: он может доигрывать, даже если из списка его уже убрали.
    now: Option<PathBuf>,
    starred: HashSet<String>,
    repeat: Repeat,
    shuffle: bool,
    speed: f32,
    pinned: bool,
    media: Option<Media>,
    /// Номер последнего запущенного файла.
    track: u32,
    /// Файл, который `main` уже отправил играть до создания окна.
    started: Option<PathBuf>,
    /// Файл включился сам после предыдущего: ошибка в нём не должна останавливать очередь.
    auto: bool,
    /// Окончание этого номера уже обработано.
    finished: u32,
    scan: u32,
    scanning: bool,
    full: bool,
    visible: bool,
    size: (f32, f32),
    full_height: f32,
    /// На сколько окно пришлось поднять, чтобы плейлист уместился на экране.
    lifted: i32,
    scroll: f32,
    hover: Hit,
    pressed: Hit,
    releasing: bool,
    /// Положение ползунка перемотки, пока его тянут.
    drag_pos: Option<f64>,
    grab: f32,
    volume: f32,
    unmuted: f32,
    last_forward: Option<Instant>,
    lengths: Sender<Vec<PathBuf>>,
    gfx: Gfx,
    effects: Vec<Effect>,
    just_shown: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    let result = APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)));
    loop {
        let next = APP.with(|a| {
            let mut a = a.try_borrow_mut().ok()?;
            let app = a.as_mut()?;
            (!app.effects.is_empty()).then(|| (app.effects.remove(0), app.hwnd))
        });
        let Some((effect, hwnd)) = next else { break };
        apply(effect, hwnd);
    }
    result
}

pub fn run(engine: Engine, first: Option<PathBuf>, paths: Vec<PathBuf>, mode: Mode, tray: bool) {
    unsafe {
        let module: HINSTANCE = GetModuleHandleW(None).unwrap().into();
        dark_menus();
        let name = shell::class();
        let class = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: module,
            lpszClassName: PCWSTR(name.as_ptr()),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(Some(module), PCWSTR(1 as _)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            &name,
            &HSTRING::from(shell::APP_NAME),
            WS_POPUP | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX,
            0,
            0,
            100,
            100,
            None,
            None,
            Some(module),
            None,
        )
        .expect("окно");
        dress(hwnd);
        engine.attach(hwnd);

        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
        let stored = |name| shell::setting(name).map(|v| v as i32);
        let width = stored("Width").map_or(WIDTH, |v| (v as f32).clamp(MIN_W, 1600.0));
        let full_height = stored("Height").map_or(FULL, |v| (v as f32).clamp(MIN_H, 1600.0));
        let volume = engine.state().volume;
        let app = App {
            hwnd,
            engine,
            lists: Default::default(),
            src: MAIN,
            view: MAIN,
            now: None,
            starred: HashSet::new(),
            repeat: match shell::setting("Repeat") {
                Some(1) => Repeat::All,
                Some(2) => Repeat::One,
                _ => Repeat::Off,
            },
            shuffle: shell::setting("Shuffle") == Some(1),
            speed: 1.0,
            pinned: false,
            media: None,
            track: 0,
            started: first,
            auto: false,
            finished: 0,
            scan: 0,
            scanning: false,
            full: false,
            visible: false,
            size: (width, HEAD),
            full_height,
            lifted: 0,
            scroll: 0.0,
            hover: Hit::None,
            pressed: Hit::None,
            releasing: false,
            drag_pos: None,
            grab: 0.0,
            volume,
            unmuted: 1.0,
            last_forward: None,
            lengths: length_reader(hwnd),
            gfx: Gfx::new(hwnd).expect("Direct2D"),
            effects: Vec::new(),
            just_shown: false,
        };
        let mut app = app;
        app.lists[FAV].replace(list::load(&shell::favorites_file()), true);
        app.lists.iter_mut().for_each(|l| l.set_shuffle(app.shuffle));
        app.star_index();
        if shell::setting("Pinned") == Some(1) {
            app.pinned = true;
            app.effects.push(Effect::Pin);
        }
        APP.with(|a| *a.borrow_mut() = Some(app));

        let (w, h) = ((width * scale) as i32, (HEAD * scale) as i32);
        let (x, y) = stored("X").zip(stored("Y")).filter(|p| on_screen(*p, w, h)).unwrap_or_else(|| {
            let area = work_area(hwnd);
            ((area.left + area.right - w) / 2, area.bottom - h - (48.0 * scale) as i32)
        });
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED);

        if !paths.is_empty() {
            with(|a| a.open(mode, paths));
        } else if !tray {
            with(|a| {
                a.full = true;
                a.effects.extend([Effect::Fit, Effect::Show]);
            });
        }
        shell::serve(hwnd);
        shell::accept_drops(hwnd);
        if !shell::is_test() {
            tray_icon(hwnd, NIM_ADD);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn dress(hwnd: HWND) {
    unsafe fn set<T>(hwnd: HWND, what: DWMWINDOWATTRIBUTE, value: T) {
        let _ = unsafe { DwmSetWindowAttribute(hwnd, what, &value as *const T as _, size_of::<T>() as u32) };
    }
    unsafe {
        set(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, 1i32);
        set(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND);
        set(hwnd, DWMWA_BORDER_COLOR, 0x003a3a3au32);
        // Окно появляется сразу, без анимации.
        set(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, 1i32);
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cyBottomHeight: 1, ..Default::default() });
    }
}

/// Тёмное меню в трее. Функция без имени, но ею пользуется и сам Проводник.
unsafe fn dark_menus() {
    unsafe {
        if let Ok(lib) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            && let Some(f) = GetProcAddress(lib, PCSTR(135 as _))
        {
            let force: extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            force(2);
        }
    }
}

fn work_area(hwnd: HWND) -> RECT {
    unsafe {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info);
        info.rcWork
    }
}

fn on_screen((x, y): (i32, i32), w: i32, h: i32) -> bool {
    let middle = POINT { x: x + w / 2, y: y + h / 2 };
    !unsafe { MonitorFromPoint(middle, MONITOR_DEFAULTTONULL) }.is_invalid()
}

/// Поток, который узнаёт длительность видимых строк. Важна только последняя просьба.
fn length_reader(hwnd: HWND) -> Sender<Vec<PathBuf>> {
    let (tx, rx) = channel::<Vec<PathBuf>>();
    let hwnd = hwnd.0 as isize;
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        while let Ok(paths) = rx.recv() {
            for path in paths {
                let length = decode::duration_of(&path).unwrap_or(0.0);
                post_box(HWND(hwnd as _), WM_LENGTH, 0, (path, length));
            }
        }
    });
    tx
}

fn post_box<T>(hwnd: HWND, msg: u32, wparam: usize, value: T) {
    let raw = Box::into_raw(Box::new(value));
    if unsafe { PostMessageW(Some(hwnd), msg, WPARAM(wparam), LPARAM(raw as isize)) }.is_err() {
        drop(unsafe { Box::from_raw(raw) });
    }
}

// ---------- Логика ----------

impl App {
    fn open(&mut self, mode: Mode, paths: Vec<PathBuf>) {
        match mode {
            Mode::Quit => return self.effects.push(Effect::Quit),
            Mode::Show => {
                if !self.visible && self.now.is_none() {
                    self.set_full(true);
                }
                return self.effects.push(Effect::Show);
            }
            _ if paths.is_empty() => return,
            Mode::Here if self.full && self.view == FAV => return self.expand(Scan::Favorite, paths),
            Mode::Add | Mode::Here => return self.expand(Scan::Add, paths),
            Mode::Open => {}
        }
        if paths.len() == 1 && !paths[0].is_dir() {
            let path = paths.into_iter().next().unwrap();
            self.view = MAIN;
            self.lists[MAIN].replace(vec![path.clone()], false);
            self.play(MAIN, 0, Way::Picked);
            if !self.visible {
                self.set_full(false);
            }
            self.effects.push(Effect::Show);
            self.search(Scan::Siblings, move || list::siblings(&path));
        } else {
            self.expand(Scan::Replace, paths);
        }
    }

    fn expand(&mut self, scan: Scan, mut paths: Vec<PathBuf>) {
        if paths.iter().all(|p| list::is_audio(p) && !p.is_dir()) {
            list::sort(&mut paths);
            self.scan += 1;
            self.scanning = false;
            self.found(Found { scan, paths });
        } else {
            self.search(scan, move || list::expand(paths));
        }
    }

    /// Папки читаются в стороне: окно и звук их не ждут.
    fn search(&mut self, scan: Scan, job: impl FnOnce() -> Vec<PathBuf> + Send + 'static) {
        self.scan += 1;
        self.scanning = true;
        let (hwnd, id) = (self.hwnd.0 as isize, self.scan);
        std::thread::spawn(move || post_box(HWND(hwnd as _), WM_SCAN, id as usize, Found { scan, paths: job() }));
    }

    fn found(&mut self, found: Found) {
        match found.scan {
            Scan::Siblings => {
                if !self.lists[MAIN].explicit {
                    self.lists[MAIN].surround(found.paths);
                    self.reveal();
                }
                self.poll();
            }
            Scan::Replace if !found.paths.is_empty() => {
                self.view = MAIN;
                self.lists[MAIN].replace(found.paths, true);
                self.scroll = 0.0;
                self.set_full(true);
                // В случайном порядке и начинать нужно со случайного файла.
                let first = if self.shuffle { list::random(self.lists[MAIN].items.len()) } else { 0 };
                self.play(MAIN, first, Way::Picked);
                self.effects.push(Effect::Show);
            }
            Scan::Add => {
                let busy = matches!(self.engine.state().status, Status::Playing | Status::Paused);
                self.view = MAIN;
                let first = self.lists[MAIN].add(found.paths, busy && self.src == MAIN);
                self.set_full(true);
                if let (Some(i), false) = (first, busy) {
                    self.play(MAIN, i, Way::Picked);
                }
                self.effects.push(Effect::Show);
            }
            Scan::Favorite => {
                self.lists[FAV].add(found.paths, true);
                self.save_favorites();
            }
            Scan::Replace => self.effects.push(Effect::Show),
        }
        self.redraw();
    }

    fn play(&mut self, list: usize, index: usize, way: Way) {
        let Some(item) = self.lists[list].items.get(index) else { return };
        let (path, name) = (item.path.clone(), item.name.clone());
        self.lists[1 - list].set_cur(None);
        self.src = list;
        match way {
            Way::Picked => self.lists[list].pick(index),
            Way::Stepped | Way::Auto => self.lists[list].set_cur(Some(index)),
        }
        self.now = Some(path.clone());
        self.auto = way == Way::Auto;
        self.drag_pos = None;
        self.track += 1;
        if self.started.take().as_ref() != Some(&path) {
            self.engine.send(Cmd::Play(path, self.track));
        }
        let title = HSTRING::from(format!("{name} — {}", shell::APP_NAME));
        let _ = unsafe { SetWindowTextW(self.hwnd, &title) };
        self.reveal();
        self.redraw();
    }

    fn next(&self) -> Option<usize> {
        self.lists[self.src].next(self.repeat != Repeat::Off)
    }

    fn prev(&self) -> Option<usize> {
        self.lists[self.src].prev(self.repeat != Repeat::Off)
    }

    fn step(&mut self, to: Option<usize>) {
        if let Some(i) = to {
            self.play(self.src, i, Way::Stepped);
        }
    }

    /// Реакция на события движка.
    fn poll(&mut self) {
        let s = self.engine.state();
        if self.pressed != Hit::Volume {
            self.volume = s.volume.sqrt();
        }
        if s.track == self.track && self.finished != self.track {
            if let Some(item) = self.lists[self.src].cur.map(|i| &mut self.lists[self.src].items[i]) {
                if s.status == Status::Playing && s.duration > 0.0 {
                    item.duration = Some(s.duration);
                }
                item.broken = s.status == Status::Error;
            }
            let over = s.status == Status::Ended || (s.status == Status::Error && self.auto);
            // Очень короткий звук может кончиться раньше, чем прочитана папка: тогда ждём соседей.
            if over && !self.scanning {
                self.finished = self.track;
                self.advance(s.status);
            }
        }
        self.tick(&s);
        self.redraw();
    }

    fn advance(&mut self, status: Status) {
        let list = &self.lists[self.src];
        let next = match (self.repeat, list.cur) {
            (Repeat::One, Some(same)) if status == Status::Ended => Some(same),
            _ => self.next(),
        };
        // Если в списке не осталось ни одного целого файла, повтор не должен крутиться вечно.
        if let Some(next) = next.filter(|_| status == Status::Ended || list.items.iter().any(|i| !i.broken)) {
            self.play(self.src, next, Way::Auto);
        }
    }

    fn tick(&self, s: &State) {
        unsafe {
            if self.visible && s.status == Status::Playing {
                // Ползунок сдвигается примерно на точку за кадр: чаще рисовать незачем.
                let ms = (s.duration * 1000.0 / 300.0).clamp(16.0, 200.0) as u32;
                SetTimer(Some(self.hwnd), TICK, ms, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TICK);
            }
            // Панель Windows обновляется чуть позже, чтобы не задерживать звук и окно.
            SetTimer(Some(self.hwnd), PANEL, 120, None);
        }
    }

    /// Медиаклавиши и панель звука Windows.
    fn panel(&mut self) {
        let status = self.engine.state().status;
        if self.media.is_none() && status != Status::Idle {
            self.media = Media::new(self.hwnd).inspect_err(|e| trace(&format!("media {e}"))).ok();
        }
        if let Some(media) = &self.media {
            let title = self.now.as_deref().map(list::title).unwrap_or_default();
            if let Err(e) = media.update(status, &title, self.prev().is_some(), self.next().is_some()) {
                trace(&format!("media {e}"));
            }
        }
    }

    fn button_pressed(&mut self, button: Button) {
        let playing = self.engine.state().status == Status::Playing;
        match button {
            Button::Next => self.step(self.next()),
            Button::Prev => self.step(self.prev()),
            Button::Play if !playing => self.toggle_play(),
            Button::Pause | Button::Stop if playing => self.engine.send(Cmd::Toggle),
            _ => {}
        }
    }

    // ---------- Избранное, режимы, файлы ----------

    fn star_index(&mut self) {
        self.starred = self.lists[FAV].items.iter().map(|i| list::key(&i.path)).collect();
    }

    fn save_favorites(&mut self) {
        self.star_index();
        let paths = self.lists[FAV].items.iter().map(|i| i.path.as_path());
        if let Err(e) = list::save(&shell::favorites_file(), paths) {
            self.effects.push(Effect::Alert(format!("Не удалось сохранить избранное: {e}")));
        }
        self.scroll = self.scroll.min(self.max_scroll());
        self.redraw();
    }

    fn is_starred(&self, path: &Path) -> bool {
        self.starred.contains(&list::key(path))
    }

    fn toggle_star(&mut self, path: &Path) {
        match self.lists[FAV].find(path) {
            Some(i) => drop(self.lists[FAV].remove(i)),
            None => drop(self.lists[FAV].add(vec![path.to_path_buf()], true)),
        }
        self.save_favorites();
    }

    fn show(&mut self, view: usize) {
        if self.view != view {
            self.view = view;
            self.scroll = 0.0;
            self.reveal();
        }
        self.redraw();
    }

    fn cycle_repeat(&mut self) {
        self.repeat = match self.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        shell::set_setting("Repeat", self.repeat as u32);
        self.changed();
    }

    fn toggle_shuffle(&mut self) {
        self.shuffle = !self.shuffle;
        self.lists.iter_mut().for_each(|l| l.set_shuffle(self.shuffle));
        shell::set_setting("Shuffle", self.shuffle as u32);
        self.changed();
    }

    /// Поменялось то, что есть куда листать: обновляем и панель Windows.
    fn changed(&self) {
        unsafe { SetTimer(Some(self.hwnd), PANEL, 120, None) };
        self.redraw();
    }

    fn set_speed(&mut self, speed: f32) {
        self.speed = speed;
        self.engine.send(Cmd::Speed(speed));
        self.redraw();
    }

    /// Файл удалён с диска: убираем отовсюду и, если он играл, идём дальше.
    fn gone(&mut self, path: &Path, was_playing: bool) {
        let current = self.now.as_deref() == Some(path);
        let starred = self.is_starred(path);
        for list in &mut self.lists {
            let explicit = list.explicit;
            while let Some(i) = list.find(path) {
                list.remove(i);
            }
            list.explicit = explicit;
        }
        if starred {
            self.save_favorites();
        }
        if current {
            match self.next().filter(|_| was_playing) {
                Some(next) => self.play(self.src, next, Way::Stepped),
                None => self.forget(),
            }
        }
        self.scroll = self.scroll.min(self.max_scroll());
        self.changed();
    }

    /// Ничего не играет.
    fn forget(&mut self) {
        self.engine.send(Cmd::Stop);
        self.now = None;
        self.lists.iter_mut().for_each(|l| l.set_cur(None));
        let _ = unsafe { SetWindowTextW(self.hwnd, &HSTRING::from(shell::APP_NAME)) };
    }

    fn set_full(&mut self, full: bool) {
        if self.full != full {
            self.full = full;
            self.effects.push(Effect::Fit);
        }
    }

    fn close(&mut self) {
        self.scan += 1;
        self.scanning = false;
        self.forget();
        if !self.lists[MAIN].explicit {
            self.lists[MAIN].replace(Vec::new(), false);
        }
        self.effects.push(Effect::Hide);
    }

    fn seek_by(&mut self, direction: f64) {
        let s = self.engine.state();
        if s.duration > 0.0 {
            // В коротких звуках шаг меньше, чтобы не перелетать через весь файл.
            let step = (s.duration / 10.0).min(5.0);
            self.engine.send(Cmd::Seek((s.pos + step * direction).max(0.0)));
        }
    }

    fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
        self.engine.send(Cmd::Volume(self.volume * self.volume));
        self.redraw();
    }

    fn toggle_play(&mut self) {
        match self.engine.state().status {
            Status::Idle | Status::Error => {
                let from = if self.lists[self.view].items.is_empty() { MAIN } else { self.view };
                match self.lists[self.src].cur {
                    Some(i) => self.play(self.src, i, Way::Stepped),
                    None => self.play(from, 0, Way::Picked),
                }
            }
            _ => self.engine.send(Cmd::Toggle),
        }
    }

    fn redraw(&self) {
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    // ---------- Геометрия ----------

    fn rect(&self, hit: Hit) -> Rect {
        let (w, h) = self.size;
        let foot = h - FOOT;
        match hit {
            Hit::Prev => Rect(12.0, 26.0, 36.0, 36.0),
            Hit::Play => Rect(50.0, 22.0, 44.0, 44.0),
            Hit::Next => Rect(96.0, 26.0, 36.0, 36.0),
            Hit::Seek => Rect(LEFT, 38.0, w - LEFT - PAD, 20.0),
            Hit::Mute => Rect(w - PAD - 92.0, 58.0, 24.0, 22.0),
            Hit::Volume => Rect(w - PAD - 64.0, 58.0, 64.0, 22.0),
            Hit::Close => Rect(w - 40.0, 6.0, 34.0, 28.0),
            Hit::Min => Rect(w - 74.0, 6.0, 34.0, 28.0),
            Hit::List => Rect(w - 108.0, 6.0, 34.0, 28.0),
            Hit::Star => Rect(w - PAD - 122.0, 58.0, 24.0, 22.0),
            Hit::Tab(t) => Rect(8.0 + t as f32 * 92.0, HEAD + 6.0, if t == MAIN { 88.0 } else { 94.0 }, 30.0),
            Hit::Pin => Rect(w - 42.0, HEAD + 6.0, 34.0, 30.0),
            Hit::Shuffle => Rect(w - 78.0, HEAD + 6.0, 34.0, 30.0),
            Hit::Repeat => Rect(w - 114.0, HEAD + 6.0, 34.0, 30.0),
            Hit::Speed => Rect(w - 162.0, HEAD + 6.0, 46.0, 30.0),
            Hit::Files => Rect(8.0, foot + 7.0, 84.0, 30.0),
            Hit::Folder => Rect(94.0, foot + 7.0, 84.0, 30.0),
            Hit::Clear => Rect(180.0, foot + 7.0, 100.0, 30.0),
            Hit::Row(i) => Rect(8.0, TOP + 6.0 + i as f32 * ROW - self.scroll, self.row_end() - 8.0, ROW),
            Hit::Remove(i) => Rect(self.row_end() - 36.0, TOP + 6.0 + i as f32 * ROW - self.scroll, 32.0, ROW),
            Hit::StarRow(i) => Rect(self.row_end() - 68.0, TOP + 6.0 + i as f32 * ROW - self.scroll, 32.0, ROW),
            // Полоса широкая, чтобы её было легко поймать; последние точки оставлены краю окна.
            Hit::Scroll => Rect(w - 25.0, TOP, 20.0, foot - TOP),
            Hit::None => Rect(0.0, 0.0, 0.0, 0.0),
        }
    }

    fn list_height(&self) -> f32 {
        (self.size.1 - TOP - FOOT).max(0.0)
    }

    fn items(&self) -> &[list::Item] {
        &self.lists[self.view].items
    }

    /// Правый край строк: рядом с ползунком они короче.
    fn row_end(&self) -> f32 {
        self.size.0 - if self.max_scroll() > 0.0 { 26.0 } else { 8.0 }
    }

    fn max_scroll(&self) -> f32 {
        (self.items().len() as f32 * ROW + 12.0 - self.list_height()).max(0.0)
    }

    /// Ползунок списка: верх и высота.
    fn thumb(&self) -> Option<(f32, f32)> {
        let (view, max) = (self.list_height(), self.max_scroll());
        (max > 0.0 && view > 0.0).then(|| {
            let height = (view * view / (view + max)).max(40.0).min(view);
            (TOP + (view - height) * self.scroll / max, height)
        })
    }

    fn scroll_to(&mut self, y: f32) {
        self.scroll = y.clamp(0.0, self.max_scroll());
        self.redraw();
    }

    fn reveal(&mut self) {
        if let Some(c) = self.lists[self.view].cur {
            let (top, view) = (c as f32 * ROW, self.list_height());
            if top < self.scroll || top + ROW + 12.0 > self.scroll + view {
                self.scroll = (top - view / 2.0 + ROW).max(0.0);
            }
        }
        self.scroll = self.scroll.min(self.max_scroll());
    }

    fn hit(&self, x: f32, y: f32) -> Hit {
        let head = [Hit::Prev, Hit::Play, Hit::Next, Hit::Seek, Hit::Star, Hit::Mute, Hit::Volume, Hit::List, Hit::Min, Hit::Close];
        if y < HEAD {
            return head.into_iter().find(|h| self.rect(*h).has(x, y)).unwrap_or(Hit::None);
        }
        if y < TOP {
            let bar = [Hit::Tab(MAIN), Hit::Tab(FAV), Hit::Speed, Hit::Repeat, Hit::Shuffle, Hit::Pin];
            return bar.into_iter().find(|h| self.rect(*h).has(x, y)).unwrap_or(Hit::None);
        }
        if y >= self.size.1 - FOOT {
            let foot = [Hit::Files, Hit::Folder, Hit::Clear];
            return foot.into_iter().find(|h| self.rect(*h).has(x, y)).unwrap_or(Hit::None);
        }
        if self.thumb().is_some() && self.rect(Hit::Scroll).has(x, y) {
            return Hit::Scroll;
        }
        let i = ((y - TOP - 6.0 + self.scroll) / ROW).floor();
        if i < 0.0 || i as usize >= self.items().len() || !self.rect(Hit::Row(i as usize)).has(x, y) {
            return Hit::None;
        }
        let i = i as usize;
        if self.rect(Hit::Remove(i)).has(x, y) {
            Hit::Remove(i)
        } else if self.view == MAIN && self.rect(Hit::StarRow(i)).has(x, y) {
            Hit::StarRow(i)
        } else {
            Hit::Row(i)
        }
    }

    // ---------- Мышь и клавиши ----------

    fn fraction(&self, of: Hit, x: f32) -> f32 {
        let r = self.rect(of);
        ((x - r.0) / r.2).clamp(0.0, 1.0)
    }

    fn mouse_down(&mut self, x: f32, y: f32) {
        self.pressed = self.hit(x, y);
        match self.pressed {
            Hit::Seek => {
                let s = self.engine.state();
                if s.duration > 0.0 && matches!(s.status, Status::Playing | Status::Paused | Status::Ended) {
                    let at = self.fraction(Hit::Seek, x) as f64 * s.duration;
                    self.drag_pos = Some(at);
                    self.engine.send(Cmd::Seek(at));
                }
            }
            Hit::Volume => self.set_volume(self.fraction(Hit::Volume, x)),
            Hit::Scroll => {
                if let Some((top, height)) = self.thumb() {
                    self.grab = if (top..top + height).contains(&y) { y - top } else { height / 2.0 };
                    self.mouse_move(x, y);
                }
            }
            _ => {}
        }
        self.redraw();
    }

    fn mouse_move(&mut self, x: f32, y: f32) {
        match self.pressed {
            Hit::Seek => {
                if self.drag_pos.is_some() {
                    self.drag_pos = Some(self.fraction(Hit::Seek, x) as f64 * self.engine.state().duration);
                    self.redraw();
                }
            }
            Hit::Volume => self.set_volume(self.fraction(Hit::Volume, x)),
            Hit::Scroll => {
                if let Some((_, height)) = self.thumb() {
                    let part = (y - self.grab - TOP) / (self.list_height() - height).max(1.0);
                    self.scroll_to(part * self.max_scroll());
                }
            }
            _ => {
                let hover = self.hit(x, y);
                if hover != self.hover {
                    self.hover = hover;
                    self.redraw();
                }
            }
        }
    }

    fn mouse_up(&mut self, x: f32, y: f32) {
        let pressed = std::mem::replace(&mut self.pressed, Hit::None);
        let hit = self.hit(x, y);
        self.hover = hit;
        if let Some(at) = self.drag_pos.take() {
            // Нажатие уже перемотало; второй раз — только если ползунок действительно потянули.
            if (at - self.engine.state().pos).abs() > 0.15 {
                self.engine.send(Cmd::Seek(at));
            }
        }
        self.redraw();
        if hit != pressed {
            return;
        }
        match hit {
            Hit::Prev => self.step(self.prev()),
            Hit::Next => self.step(self.next()),
            Hit::Play => self.toggle_play(),
            Hit::Mute => self.toggle_mute(),
            Hit::List => {
                self.set_full(!self.full);
            }
            Hit::Min => self.effects.push(Effect::Minimize),
            Hit::Close => self.close(),
            Hit::Star => {
                if let Some(path) = self.now.clone() {
                    self.toggle_star(&path);
                }
            }
            Hit::StarRow(i) => {
                let path = self.items()[i].path.clone();
                self.toggle_star(&path);
            }
            Hit::Tab(t) => self.show(t),
            Hit::Speed => self.effects.push(Effect::SpeedMenu),
            Hit::Repeat => self.cycle_repeat(),
            Hit::Shuffle => self.toggle_shuffle(),
            Hit::Pin => {
                self.pinned = !self.pinned;
                shell::set_setting("Pinned", self.pinned as u32);
                self.effects.push(Effect::Pin);
            }
            Hit::Row(i) => self.play(self.view, i, Way::Picked),
            Hit::Remove(i) => self.remove(i),
            Hit::Files => self.effects.push(Effect::PickFiles),
            Hit::Folder => self.effects.push(Effect::PickFolder),
            Hit::Clear if self.view == MAIN => {
                self.scan += 1;
                self.scanning = false;
                if self.src == MAIN {
                    self.forget();
                }
                self.lists[MAIN].replace(Vec::new(), true);
                self.scroll = 0.0;
                self.changed();
            }
            _ => {}
        }
    }

    fn remove(&mut self, i: usize) {
        if self.view == FAV {
            // Из избранного файл уходит, но играть не перестаёт.
            let path = self.lists[FAV].items[i].path.clone();
            return self.toggle_star(&path);
        }
        if self.lists[MAIN].remove(i) {
            let playing = self.engine.state().status == Status::Playing;
            match self.next().filter(|_| playing) {
                Some(next) => self.play(MAIN, next, Way::Stepped),
                None => self.forget(),
            }
        }
        self.scroll = self.scroll.min(self.max_scroll());
        self.changed();
    }

    /// Правая кнопка: в списке — меню строки, на шапке — меню того, что играет.
    fn right_click(&mut self, x: f32, y: f32) {
        let target = match self.hit(x, y) {
            Hit::Row(i) | Hit::StarRow(i) | Hit::Remove(i) => Some((self.items()[i].path.clone(), Some(i))),
            _ if y < HEAD => self.now.clone().map(|p| (p, None)),
            _ => None,
        };
        if let Some((path, row)) = target {
            self.effects.push(Effect::FileMenu(path, row));
        }
    }

    fn wheel(&mut self, y: f32, notches: f32) {
        if y < HEAD {
            self.set_volume(self.volume + notches * 0.05);
        } else {
            self.scroll_to(self.scroll - notches * ROW * 3.0);
        }
    }

    /// `false` — клавиша не наша, пусть её обработает Windows.
    fn key(&mut self, key: VIRTUAL_KEY) -> bool {
        let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
        match key {
            VK_SPACE => self.toggle_play(),
            VK_LEFT if ctrl => self.step(self.prev()),
            VK_RIGHT if ctrl => self.step(self.next()),
            VK_LEFT => self.seek_by(-1.0),
            VK_RIGHT => self.seek_by(1.0),
            VK_UP | VK_PRIOR => self.step(self.prev()),
            VK_DOWN | VK_NEXT => self.step(self.next()),
            VK_ESCAPE => self.close(),
            VK_O if ctrl => self.effects.push(Effect::PickFiles),
            VK_C if ctrl => {
                if let Some(path) = &self.now {
                    let _ = shell::copy_file(path);
                }
            }
            VK_S => self.toggle_shuffle(),
            VK_R => self.cycle_repeat(),
            VK_M => self.toggle_mute(),
            VK_F => {
                if let Some(path) = self.now.clone() {
                    self.toggle_star(&path);
                }
            }
            _ => return false,
        }
        true
    }

    fn toggle_mute(&mut self) {
        if self.volume > 0.0 {
            self.unmuted = self.volume;
            self.set_volume(0.0);
        } else {
            self.set_volume(self.unmuted);
        }
    }

    // ---------- Рисование ----------

    fn paint(&mut self) {
        if self.gfx.begin(self.hwnd).is_err() {
            return;
        }
        let s = self.engine.state();
        let g = &self.gfx;
        let (w, _) = self.size;
        g.clear();

        // Название и сообщения.
        let title = Rect(LEFT, 9.0, w - 116.0 - LEFT, 24.0);
        match &self.now {
            Some(path) => g.text(&list::title(path), &g.title, title, TEXT),
            None => g.text("Ничего не играет", &g.title, title, DIM),
        }

        // Управление.
        let can = |ok: bool| if ok { TEXT } else { OFF };
        self.button(Hit::Prev, I_PREV, &g.icon, can(self.prev().is_some()), 6.0);
        self.button(Hit::Next, I_NEXT, &g.icon, can(self.next().is_some()), 6.0);
        let r = self.rect(Hit::Play);
        let fill = if self.pressed == Hit::Play { PRESSED } else if self.hover == Hit::Play { 0x393939 } else { ACTIVE };
        g.fill(r, 22.0, fill);
        let playing = s.status == Status::Playing;
        g.text(if playing { I_PAUSE } else { I_PLAY }, &g.icon_big, r, can(self.now.is_some() || self.lists.iter().any(|l| !l.items.is_empty())));
        self.button(Hit::List, I_LIST, &g.icon, if self.full { TEXT } else { DIM }, 5.0);
        self.button(Hit::Min, I_MIN, &g.icon_small, DIM, 5.0);
        self.button(Hit::Close, I_CLOSE, &g.icon_small, DIM, 5.0);

        // Перемотка.
        let current = s.track == self.track && self.now.is_some();
        let (pos, dur) = if current { (self.drag_pos.unwrap_or(s.pos), s.duration) } else { (0.0, 0.0) };
        let part = if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
        self.slider(Hit::Seek, part, current && dur > 0.0);
        let under = Rect(LEFT, 58.0, w - LEFT - PAD - 126.0, 22.0);
        if current && s.status == Status::Error {
            g.text(&self.engine.error(), &g.small, under, TEXT);
        } else if current {
            let time = if dur > 0.0 { format!("{} / {}", clock(pos, dur), clock(dur, dur)) } else { clock(pos, 60.0) };
            g.text(&time, &g.small, under, DIM);
        }

        if let Some(path) = &self.now {
            let on = self.is_starred(path);
            self.button(Hit::Star, if on { I_STARRED } else { I_STAR }, &g.icon, if on { TEXT } else { DIM }, 5.0);
        }

        // Громкость.
        self.button(Hit::Mute, if self.volume > 0.0 { I_VOLUME } else { I_MUTE }, &g.icon, DIM, 5.0);
        self.slider(Hit::Volume, self.volume, true);

        if self.full && self.size.1 > TOP + FOOT {
            self.paint_bar();
            self.paint_list(&s);
        }
        let lost = self.gfx.end().is_err();
        if lost {
            self.redraw();
        }
        if std::mem::take(&mut self.just_shown) {
            trace("shown");
        }
        self.ask_lengths();
    }

    fn button(&self, hit: Hit, icon: &str, format: &IDWriteTextFormat, color: u32, radius: f32) {
        let r = self.rect(hit);
        if color != OFF && self.hover == hit {
            self.gfx.fill(r, radius, if self.pressed == hit { PRESSED } else { ACTIVE });
        }
        let color = if color == DIM && self.hover == hit { TEXT } else { color };
        self.gfx.text(icon, format, r, color);
    }

    fn slider(&self, hit: Hit, part: f32, enabled: bool) {
        let g = &self.gfx;
        let r = self.rect(hit);
        let middle = r.1 + r.3 / 2.0;
        g.fill(Rect(r.0, middle - 1.5, r.2, 3.0), 1.5, RAIL);
        if !enabled {
            return;
        }
        let x = r.2 * part;
        g.fill(Rect(r.0, middle - 1.5, x, 3.0), 1.5, 0xd8d8d8);
        if self.hover == hit || self.pressed == hit {
            g.fill(Rect(r.0 + x - 5.0, middle - 5.0, 10.0, 10.0), 5.0, 0xffffff);
        }
    }

    fn visible_rows(&self) -> std::ops::Range<usize> {
        let first = ((self.scroll - 6.0) / ROW).max(0.0) as usize;
        let count = (self.list_height() / ROW) as usize + 2;
        first.min(self.items().len())..(first + count).min(self.items().len())
    }

    fn paint_bar(&self) {
        let g = &self.gfx;
        g.fill(Rect(0.0, HEAD - 1.0, self.size.0, 1.0), 0.0, LINE);
        for (tab, name) in [(MAIN, "Плейлист"), (FAV, "Избранное")] {
            let r = self.rect(Hit::Tab(tab));
            let (chosen, hovered) = (self.view == tab, self.hover == Hit::Tab(tab));
            if chosen || hovered {
                g.fill(r, 5.0, if chosen { ACTIVE } else { HOVER });
            }
            g.text(name, &g.center, r, if chosen || hovered { TEXT } else { DIM });
        }
        // Включённый режим подсвечен плашкой, выключенный — просто серый значок.
        let mode = |hit: Hit, text: &str, format: &IDWriteTextFormat, on: bool| {
            let r = self.rect(hit);
            let hovered = self.hover == hit;
            if on || hovered {
                g.fill(r, 5.0, if self.pressed == hit { PRESSED } else if on { ACTIVE } else { HOVER });
            }
            g.text(text, format, r, if on || hovered { TEXT } else { DIM });
        };
        mode(Hit::Speed, &speed_name(self.speed), &g.number, self.speed != 1.0);
        let repeat = if self.repeat == Repeat::One { I_REPEAT_ONE } else { I_REPEAT };
        mode(Hit::Repeat, repeat, &g.icon, self.repeat != Repeat::Off);
        mode(Hit::Shuffle, I_SHUFFLE, &g.icon, self.shuffle);
        mode(Hit::Pin, I_PIN, &g.icon, self.pinned);
    }

    fn paint_list(&self, s: &State) {
        let g = &self.gfx;
        let (w, h) = self.size;
        let foot = h - FOOT;
        g.clip(Rect(0.0, TOP, w, foot - TOP));
        if self.items().is_empty() {
            let hint = if self.view == FAV { "Отметьте звук звёздочкой — он появится здесь" } else { "Перетащите сюда файлы или папку" };
            g.text(hint, &g.center, Rect(0.0, TOP, w, foot - TOP), DIM);
        }
        for i in self.visible_rows() {
            let item = &self.items()[i];
            let r = self.rect(Hit::Row(i));
            let hovered = matches!(self.hover, Hit::Row(n) | Hit::StarRow(n) | Hit::Remove(n) if n == i);
            let current = self.lists[self.view].cur == Some(i);
            let starred = self.view == MAIN && self.is_starred(&item.path);
            if current || hovered {
                g.fill(r, 5.0, if current { ACTIVE } else { HOVER });
            }
            let mark = Rect(r.0 + 4.0, r.1, 34.0, r.3);
            if current && s.status != Status::Idle {
                let icon = if s.status == Status::Playing { I_PLAY } else { I_PAUSE };
                g.text(icon, &g.icon_small, mark, TEXT);
            } else {
                g.text(&(i + 1).to_string(), &g.number, mark, DIM);
            }
            let color = if item.broken { OFF } else if current { TEXT } else { 0xcfcfcf };
            g.text(&item.name, &g.body, Rect(r.0 + 44.0, r.1, r.2 - 44.0 - if starred || hovered { 90.0 } else { 64.0 }, r.3), color);
            if self.view == MAIN && (starred || hovered) {
                // Без указателя звёздочка стоит левее времени, под указателем — левее крестика.
                let over = self.hover == Hit::StarRow(i);
                let place = if hovered { self.rect(Hit::StarRow(i)) } else { Rect(r.0 + r.2 - 88.0, r.1, 24.0, r.3) };
                g.text(if starred { I_STARRED } else { I_STAR }, &g.icon_star, place, if over { TEXT } else { DIM });
            }
            if hovered {
                let over = self.hover == Hit::Remove(i);
                g.text(I_CLOSE, &g.icon_small, self.rect(Hit::Remove(i)), if over { TEXT } else { DIM });
            } else {
                let right = Rect(r.0 + r.2 - 62.0, r.1, 50.0, r.3);
                match item.duration {
                    _ if item.broken => g.text("ошибка", &g.right, right, DIM),
                    Some(d) if d > 0.0 => g.text(&clock(d, 60.0f64.max(d)), &g.right, right, DIM),
                    _ => {}
                }
            }
        }
        if let Some((top, height)) = self.thumb() {
            let held = self.pressed == Hit::Scroll;
            let wide = self.hover == Hit::Scroll || held;
            let (x, width) = if wide { (w - 19.0, 9.0) } else { (w - 16.0, 6.0) };
            if wide {
                g.fill(Rect(x, TOP + 2.0, width, foot - TOP - 4.0), width / 2.0, HOVER);
            }
            let shade = if held { 0xa6a6a6 } else if wide { 0x8a8a8a } else { 0x5a5a5a };
            g.fill(Rect(x, top + 2.0, width, height - 4.0), width / 2.0, shade);
        }
        g.unclip();

        g.fill(Rect(0.0, foot, w, 1.0), 0.0, LINE);
        let any = !self.items().is_empty();
        for (hit, icon, text, on) in
            [(Hit::Files, I_FILE, "Файлы", true), (Hit::Folder, I_FOLDER, "Папка", true), (Hit::Clear, I_CLEAR, "Очистить", any)]
        {
            if hit == Hit::Clear && self.view == FAV {
                continue;
            }
            let r = self.rect(hit);
            if on && self.hover == hit {
                g.fill(r, 5.0, if self.pressed == hit { PRESSED } else { ACTIVE });
            }
            let color = if !on { OFF } else if self.hover == hit { TEXT } else { 0xc4c4c4 };
            g.text(icon, &g.icon, Rect(r.0 + 6.0, r.1, 24.0, r.3), color);
            g.text(text, &g.small, Rect(r.0 + 33.0, r.1, r.2 - 33.0, r.3), color);
        }
        if any {
            g.text(&count(self.items().len()), &g.right, Rect(290.0, foot, w - 290.0 - PAD, FOOT), DIM);
        }
    }

    fn ask_lengths(&mut self) {
        if !self.full {
            return;
        }
        let rows = self.visible_rows();
        let wanted: Vec<PathBuf> = self.lists[self.view].items[rows]
            .iter_mut()
            .filter(|i| i.duration.is_none() && !i.asked)
            .map(|i| {
                i.asked = true;
                i.path.clone()
            })
            .collect();
        if !wanted.is_empty() {
            let _ = self.lengths.send(wanted);
        }
    }

    fn got_length(&mut self, path: &Path, length: f64) {
        for item in self.lists.iter_mut().flat_map(|l| &mut l.items).filter(|i| i.duration.is_none() && i.path == path) {
            item.duration = Some(length);
        }
        self.redraw();
    }
}

/// Время; у коротких звуков — с десятыми долями.
fn clock(t: f64, total: f64) -> String {
    if total < 10.0 {
        let tenths = (t * 10.0) as u64;
        return format!("0:{:02},{}", tenths / 10, tenths % 10);
    }
    let t = t as u64;
    match t / 3600 {
        0 => format!("{}:{:02}", t / 60, t % 60),
        h => format!("{h}:{:02}:{:02}", t / 60 % 60, t % 60),
    }
}

fn speed_name(speed: f32) -> String {
    format!("{speed}×").replace('.', ",")
}

fn count(n: usize) -> String {
    let word = match (n % 10, n % 100) {
        (_, 11..=14) => "файлов",
        (1, _) => "файл",
        (2..=4, _) => "файла",
        _ => "файлов",
    };
    format!("{n} {word}")
}

// ---------- Графика ----------

/// x, y, ширина, высота.
#[derive(Clone, Copy)]
struct Rect(f32, f32, f32, f32);

impl Rect {
    fn has(&self, x: f32, y: f32) -> bool {
        x >= self.0 && x < self.0 + self.2 && y >= self.1 && y < self.1 + self.3
    }
    fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F { left: self.0, top: self.1, right: self.0 + self.2, bottom: self.1 + self.3 }
    }
}

struct Gfx {
    factory: ID2D1Factory,
    window: Option<ID2D1HwndRenderTarget>,
    target: Option<(ID2D1RenderTarget, ID2D1SolidColorBrush)>,
    title: IDWriteTextFormat,
    body: IDWriteTextFormat,
    small: IDWriteTextFormat,
    center: IDWriteTextFormat,
    right: IDWriteTextFormat,
    number: IDWriteTextFormat,
    icon: IDWriteTextFormat,
    icon_big: IDWriteTextFormat,
    icon_small: IDWriteTextFormat,
    icon_star: IDWriteTextFormat,
}

fn color(rgb: u32) -> D2D1_COLOR_F {
    let c = |shift: u32| ((rgb >> shift) & 0xff) as f32 / 255.0;
    D2D1_COLOR_F { r: c(16), g: c(8), b: c(0), a: 1.0 }
}

impl Gfx {
    fn new(hwnd: HWND) -> Result<Gfx> {
        unsafe {
            let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let format = |font: PCWSTR, size: f32, bold: bool, align: DWRITE_TEXT_ALIGNMENT| -> Result<IDWriteTextFormat> {
                let weight = if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
                let f = write.CreateTextFormat(font, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru"))?;
                f.SetTextAlignment(align)?;
                f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                let dots = write.CreateEllipsisTrimmingSign(&f)?;
                f.SetTrimming(&DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() }, &dots)?;
                Ok(f)
            };
            let (ui, icons) = (w!("Segoe UI Variable Text"), w!("Segoe Fluent Icons"));
            let (left, center, right) = (DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_TRAILING);
            let mut gfx = Gfx {
                factory: D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
                window: None,
                target: None,
                title: format(ui, 14.0, true, left)?,
                body: format(ui, 13.0, false, left)?,
                small: format(ui, 12.0, false, left)?,
                center: format(ui, 13.0, false, center)?,
                right: format(ui, 12.0, false, right)?,
                number: format(ui, 12.0, false, center)?,
                icon: format(icons, 14.0, false, center)?,
                icon_big: format(icons, 18.0, false, center)?,
                icon_small: format(icons, 10.0, false, center)?,
                icon_star: format(icons, 12.0, false, center)?,
            };
            gfx.connect(hwnd)?;
            Ok(gfx)
        }
    }

    /// Окно маленькое, поэтому рисует процессор: не нужно ждать запуска видеодрайвера.
    fn connect(&mut self, hwnd: HWND) -> Result<()> {
        unsafe {
            let mut r = RECT::default();
            GetClientRect(hwnd, &mut r)?;
            let dpi = GetDpiForWindow(hwnd) as f32;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                dpiX: dpi,
                dpiY: dpi,
                ..Default::default()
            };
            let window = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U { width: r.right.max(1) as u32, height: r.bottom.max(1) as u32 },
                presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY,
            };
            let target = self.factory.CreateHwndRenderTarget(&props, &window)?;
            self.target = Some(Self::brushed(target.cast()?)?);
            self.window = Some(target);
            Ok(())
        }
    }

    unsafe fn brushed(target: ID2D1RenderTarget) -> Result<(ID2D1RenderTarget, ID2D1SolidColorBrush)> {
        unsafe {
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let brush = target.CreateSolidColorBrush(&color(TEXT), None)?;
            Ok((target, brush))
        }
    }

    /// Холст в памяти: для снимка окна.
    unsafe fn canvas(&self, hwnd: HWND, dc: HDC) -> Result<(ID2D1RenderTarget, ID2D1SolidColorBrush)> {
        unsafe {
            let mut r = RECT::default();
            GetClientRect(hwnd, &mut r)?;
            let dpi = GetDpiForWindow(hwnd) as f32;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: dpi,
                dpiY: dpi,
                ..Default::default()
            };
            let target = self.factory.CreateDCRenderTarget(&props)?;
            target.BindDC(dc, &r)?;
            Self::brushed(target.cast()?)
        }
    }

    fn resize(&mut self, w: u32, h: u32, dpi: f32) {
        if let Some(t) = &self.window {
            unsafe {
                t.SetDpi(dpi, dpi);
                if t.Resize(&D2D_SIZE_U { width: w.max(1), height: h.max(1) }).is_err() {
                    self.target = None;
                }
            }
        }
    }

    fn begin(&mut self, hwnd: HWND) -> Result<()> {
        if self.target.is_none() {
            self.connect(hwnd)?;
        }
        unsafe { self.target.as_ref().unwrap().0.BeginDraw() };
        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        let done = match &self.target {
            Some((t, _)) => unsafe { t.EndDraw(None, None) },
            None => Ok(()),
        };
        if done.is_err() {
            self.target = None;
        }
        done
    }

    fn clear(&self) {
        if let Some((t, _)) = &self.target {
            unsafe { t.Clear(Some(&color(BG))) };
        }
    }

    fn fill(&self, r: Rect, radius: f32, rgb: u32) {
        if let Some((t, brush)) = &self.target {
            unsafe {
                brush.SetColor(&color(rgb));
                if radius > 0.0 {
                    t.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r.d2d(), radiusX: radius, radiusY: radius }, brush);
                } else {
                    t.FillRectangle(&r.d2d(), brush);
                }
            }
        }
    }

    fn text(&self, s: &str, format: &IDWriteTextFormat, r: Rect, rgb: u32) {
        if let Some((t, brush)) = &self.target {
            let wide: Vec<u16> = s.encode_utf16().collect();
            unsafe {
                brush.SetColor(&color(rgb));
                t.DrawText(&wide, format, &r.d2d(), brush, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            }
        }
    }

    fn clip(&self, r: Rect) {
        if let Some((t, _)) = &self.target {
            unsafe { t.PushAxisAlignedClip(&r.d2d(), D2D1_ANTIALIAS_MODE_ALIASED) };
        }
    }

    fn unclip(&self) {
        if let Some((t, _)) = &self.target {
            unsafe { t.PopAxisAlignedClip() };
        }
    }
}

// ---------- Окно и система ----------

fn apply(effect: Effect, hwnd: HWND) {
    unsafe {
        match effect {
            Effect::Show => {
                with(|a| {
                    a.just_shown |= !a.visible;
                    a.visible = true;
                    let s = a.engine.state();
                    a.tick(&s);
                });
                if shell::is_test() {
                    // Проверки не должны отбирать фокус у того, чем занят человек.
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                } else {
                    let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
                    come_forward(hwnd);
                }
                let _ = UpdateWindow(hwnd);
            }
            Effect::Hide => {
                remember(hwnd);
                with(|a| {
                    a.visible = false;
                    a.hover = Hit::None;
                    let _ = KillTimer(Some(hwnd), TICK);
                });
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            Effect::Minimize => {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
            Effect::Fit => fit(hwnd),
            Effect::PickFiles | Effect::PickFolder => {
                if let Ok(paths) = pick(hwnd, matches!(effect, Effect::PickFolder)) {
                    with(|a| a.open(Mode::Here, paths));
                }
            }
            Effect::Menu => menu(hwnd),
            Effect::SpeedMenu => speed_menu(hwnd),
            Effect::FileMenu(path, row) => file_menu(hwnd, path, row),
            Effect::Delete(path) => delete(hwnd, path),
            Effect::Alert(text) => {
                MessageBoxW(Some(hwnd), &HSTRING::from(text), &HSTRING::from(shell::APP_NAME), MB_ICONWARNING);
            }
            Effect::Pin => {
                let place = if with(|a| a.pinned) == Some(true) { HWND_TOPMOST } else { HWND_NOTOPMOST };
                let _ = SetWindowPos(hwnd, Some(place), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                with(|a| a.redraw());
            }
            Effect::Quit => {
                remember(hwnd);
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

/// Приводит высоту окна к текущему виду, не давая ему уйти за край экрана.
fn fit(hwnd: HWND) {
    let Some((full, height, lifted)) = with(|a| (a.full, a.full_height, std::mem::take(&mut a.lifted))) else { return };
    unsafe {
        // У свёрнутого окна размеры ненастоящие: сначала возвращаем его на место.
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        let area = work_area(hwnd);
        let h = (if full { height } else { HEAD } * scale).round() as i32;
        let mut y = r.top + lifted;
        if full {
            let up = (y + h - area.bottom).max(0).min((y - area.top).max(0));
            y -= up;
            with(|a| a.lifted = up);
        }
        let _ = SetWindowPos(hwnd, None, r.left, y, r.right - r.left, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    with(|a| {
        a.reveal();
        a.redraw();
    });
}

fn come_forward(hwnd: HWND) {
    unsafe {
        if SetForegroundWindow(hwnd).as_bool() && GetForegroundWindow() == hwnd {
            return;
        }
        // Windows не пускает фоновую программу вперёд; на время подключаемся к вводу активного окна.
        let other = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let me = windows::Win32::System::Threading::GetCurrentThreadId();
        if other != 0 && other != me {
            let _ = windows::Win32::System::Threading::AttachThreadInput(me, other, true);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            let _ = windows::Win32::System::Threading::AttachThreadInput(me, other, false);
        }
    }
}

fn remember(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return;
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return;
        }
        let Some((w, h, lifted)) = with(|a| (a.size.0, a.full_height, a.lifted)) else { return };
        for (name, v) in [("X", r.left), ("Y", r.top + lifted), ("Width", w.round() as i32), ("Height", h.round() as i32)] {
            shell::set_setting(name, v as u32);
        }
    }
}

fn pick(hwnd: HWND, folder: bool) -> Result<Vec<PathBuf>> {
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mode = if folder { FOS_PICKFOLDERS } else { FOS_FILEMUSTEXIST };
        dialog.SetOptions(dialog.GetOptions()? | FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM | mode)?;
        if !folder {
            let masks = HSTRING::from(list::EXTS.map(|e| format!("*.{e}")).join(";"));
            dialog.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: w!("Звуковые файлы"), pszSpec: PCWSTR(masks.as_ptr()) }])?;
        }
        dialog.Show(Some(hwnd))?;
        let items = dialog.GetResults()?;
        (0..items.GetCount()?)
            .map(|i| {
                let name = items.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
                let path = PathBuf::from(name.to_hstring().to_os_string());
                CoTaskMemFree(Some(name.0 as _));
                Ok(path)
            })
            .collect()
    }
}

fn tray_icon(hwnd: HWND, action: NOTIFY_ICON_MESSAGE) {
    unsafe {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            ..Default::default()
        };
        if action == NIM_ADD {
            let module = GetModuleHandleW(None).unwrap_or_default();
            let size = GetSystemMetrics(SM_CXSMICON);
            if let Ok(icon) = LoadImageW(Some(module.into()), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_SHARED) {
                data.hIcon = HICON(icon.0);
            }
            for (to, from) in data.szTip.iter_mut().zip(shell::APP_NAME.encode_utf16()) {
                *to = from;
            }
        }
        let _ = Shell_NotifyIconW(action, &data);
    }
}

fn menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        let auto = shell::autostart();
        let _ = AppendMenuW(menu, MF_STRING, 1, w!("Открыть"));
        let _ = AppendMenuW(menu, MF_STRING | if auto { MF_CHECKED } else { MF_UNCHECKED }, 2, w!("Запускать вместе с Windows"));
        let _ = AppendMenuW(menu, MF_STRING, 3, w!("Сделать плеером по умолчанию"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let _ = AppendMenuW(menu, MF_STRING, 4, w!("Выход"));
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Иначе меню не закроется щелчком мимо него.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN, p.x, p.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        match chosen.0 {
            1 => drop(with(|a| a.open(Mode::Show, Vec::new()))),
            2 => shell::set_autostart(!auto),
            3 => shell::open_default_apps(),
            4 => apply(Effect::Quit, hwnd),
            _ => {}
        }
    }
}

/// Показывает меню у указателя и возвращает выбранный пункт (0 — ничего).
fn choose(hwnd: HWND, items: &[(usize, &str, bool)]) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        for (id, text, checked) in items {
            let _ = match *id {
                0 => AppendMenuW(menu, MF_SEPARATOR, 0, None),
                id => AppendMenuW(menu, MF_STRING | if *checked { MF_CHECKED } else { MF_UNCHECKED }, id, &HSTRING::from(*text)),
            };
        }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, p.x, p.y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        chosen.0 as usize
    }
}

fn speed_menu(hwnd: HWND) {
    let now = with(|a| a.speed).unwrap_or(1.0);
    let names = SPEEDS.map(speed_name);
    let items: Vec<_> = names.iter().enumerate().map(|(i, n)| (i + 1, n.as_str(), SPEEDS[i] == now)).collect();
    if let Some(speed) = choose(hwnd, &items).checked_sub(1).and_then(|i| SPEEDS.get(i)) {
        with(|a| a.set_speed(*speed));
    }
}

fn file_menu(hwnd: HWND, path: PathBuf, row: Option<usize>) {
    let Some((starred, view)) = with(|a| (a.is_starred(&path), a.view)) else { return };
    let star = if starred { "Убрать из избранного" } else { "Добавить в избранное" };
    let mut items = vec![(1, "Показать в папке", false), (2, "Копировать файл", false), (0, "", false), (3, star, false)];
    // В избранном «убрать из списка» и «убрать из избранного» — одно и то же.
    if row.is_some() && view == MAIN {
        items.push((4, "Убрать из плейлиста", false));
    }
    items.extend([(0, "", false), (5, "Удалить файл в корзину", false)]);
    let chosen = choose(hwnd, &items);
    act(chosen, path);
}

fn act(chosen: usize, path: PathBuf) {
    with(|a| match chosen {
        1 => shell::reveal(&path),
        2 => {
            if let Err(e) = shell::copy_file(&path) {
                a.effects.push(Effect::Alert(format!("Не удалось скопировать файл: {}", e.message())));
            }
        }
        3 => a.toggle_star(&path),
        // Пока меню было открыто, список мог измениться: строку ищем заново.
        4 => {
            if let Some(i) = a.lists[MAIN].find(&path) {
                a.view = MAIN;
                a.remove(i);
            }
        }
        5 => a.effects.push(Effect::Delete(path)),
        _ => {}
    });
}

/// Из списков файл уходит сразу, а корзина работает в стороне: Windows бывает занята ею секунды.
fn delete(hwnd: HWND, path: PathBuf) {
    let Some(starred) = with(|a| {
        let playing = a.engine.state().status == Status::Playing;
        let starred = a.is_starred(&path);
        if a.now.as_deref() == Some(&path) {
            // Играющий файл сначала нужно закрыть.
            a.engine.release();
        }
        a.gone(&path, playing);
        starred
    }) else {
        return;
    };
    let hwnd = hwnd.0 as isize;
    std::thread::spawn(move || {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let gone = shell::recycle(HWND(hwnd as _), &path);
        trace(if gone { "recycled" } else { "not recycled" });
        if !gone {
            post_box(HWND(hwnd as _), WM_KEPT, starred as usize, path);
        }
    });
}

/// Снимок окна в BMP, минуя экран.
fn shoot(app: &mut App) -> std::io::Result<()> {
    let Some(file) = std::env::var_os("GRAPHITE_SHOT") else { return Ok(()) };
    unsafe {
        let mut r = RECT::default();
        GetClientRect(app.hwnd, &mut r)?;
        let header = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: r.right,
            biHeight: -r.bottom,
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        };
        let info = BITMAPINFO { bmiHeader: header, ..Default::default() };
        let mut bits = std::ptr::null_mut();
        let dc = CreateCompatibleDC(None);
        let bitmap = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let old = SelectObject(dc, bitmap.into());
        let canvas = app.gfx.canvas(app.hwnd, dc)?;
        let screen = app.gfx.target.replace(canvas);
        app.paint();
        app.gfx.target = screen;
        let _ = GdiFlush();
        let size = (r.right * r.bottom * 4) as usize;
        let mut data = Vec::with_capacity(size + 54);
        data.extend_from_slice(b"BM");
        for v in [size as u32 + 54, 0, 54] {
            data.extend_from_slice(&v.to_le_bytes());
        }
        data.extend_from_slice(std::slice::from_raw_parts(&header as *const _ as *const u8, 40));
        data.extend_from_slice(std::slice::from_raw_parts(bits as *const u8, size));
        SelectObject(dc, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
        std::fs::write(file, data)
    }
}

fn point(l: LPARAM) -> (i32, i32) {
    (l.0 as i16 as i32, (l.0 >> 16) as i16 as i32)
}

/// Края для растягивания, шапка для перетаскивания, остальное — обычная область окна.
fn hit_frame(hwnd: HWND, l: LPARAM) -> LRESULT {
    unsafe {
        let (sx, sy) = point(l);
        let mut p = POINT { x: sx, y: sy };
        let _ = ScreenToClient(hwnd, &mut p);
        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
        let (x, y) = (p.x as f32 / scale, p.y as f32 / scale);
        let code = with(|a| {
            let (w, h) = a.size;
            let edge = 5.0;
            let (left, right) = (x < edge, x >= w - edge);
            let (top, bottom) = (a.full && y < edge, a.full && y >= h - edge);
            match (left, right, top, bottom) {
                (true, _, true, _) => HTTOPLEFT,
                (_, true, true, _) => HTTOPRIGHT,
                (true, _, _, true) => HTBOTTOMLEFT,
                (_, true, _, true) => HTBOTTOMRIGHT,
                (true, ..) => HTLEFT,
                (_, true, ..) => HTRIGHT,
                (_, _, true, _) => HTTOP,
                (_, _, _, true) => HTBOTTOM,
                _ if y < HEAD && a.hit(x, y) == Hit::None => HTCAPTION,
                _ => HTCLIENT,
            }
        });
        LRESULT(code.unwrap_or(HTCLIENT) as isize)
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    static TASKBAR: AtomicIsize = AtomicIsize::new(0);
    let done = LRESULT(0);
    unsafe {
        let scale = || GetDpiForWindow(hwnd) as f32 / 96.0;
        let at = || {
            let (x, y) = point(l);
            (x as f32 / scale(), y as f32 / scale())
        };
        match msg {
            WM_CREATE => {
                TASKBAR.store(RegisterWindowMessageW(w!("TaskbarCreated")) as isize, Ordering::Relaxed);
            }
            WM_NCCALCSIZE if w.0 != 0 => return done,
            WM_NCACTIVATE => return DefWindowProcW(hwnd, msg, w, LPARAM(-1)),
            WM_NCHITTEST => return hit_frame(hwnd, l),
            WM_ERASEBKGND => return LRESULT(1),
            WM_SHOT if shell::is_test() => {
                let (x, y) = at();
                with(|a| {
                    a.hover = a.hit(x, y);
                    let _ = shoot(a);
                    a.hover = Hit::None;
                });
                return done;
            }
            WM_PAINT => {
                with(|a| a.paint());
                let _ = ValidateRect(Some(hwnd), None);
                return done;
            }
            WM_SIZE if w.0 as u32 != SIZE_MINIMIZED => {
                let (pw, ph) = (l.0 as u32 & 0xffff, (l.0 as u32) >> 16);
                let k = scale();
                with(|a| {
                    a.size = (pw as f32 / k, ph as f32 / k);
                    a.gfx.resize(pw, ph, k * 96.0);
                    a.scroll = a.scroll.min(a.max_scroll());
                    a.redraw();
                });
                return done;
            }
            WM_GETMINMAXINFO => {
                let k = scale();
                let info = &mut *(l.0 as *mut MINMAXINFO);
                let full = with(|a| a.full).unwrap_or(false);
                info.ptMinTrackSize.x = (MIN_W * k) as i32;
                info.ptMinTrackSize.y = (if full { MIN_H } else { HEAD } * k) as i32;
                return done;
            }
            WM_EXITSIZEMOVE => {
                with(|a| {
                    a.lifted = 0;
                    if a.full {
                        a.full_height = a.size.1;
                    }
                });
                remember(hwnd);
                return done;
            }
            WM_DPICHANGED => {
                let r = &*(l.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                return done;
            }
            WM_MOUSEMOVE => {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut track);
                let (x, y) = at();
                with(|a| a.mouse_move(x, y));
                return done;
            }
            WM_MOUSELEAVE => {
                with(|a| {
                    if a.pressed == Hit::None {
                        a.hover = Hit::None;
                        a.redraw();
                    }
                });
                return done;
            }
            WM_LBUTTONDOWN => {
                SetCapture(hwnd);
                let (x, y) = at();
                with(|a| a.mouse_down(x, y));
                return done;
            }
            WM_LBUTTONUP => {
                // Сами отпускаем мышь — это не отмена нажатия.
                with(|a| a.releasing = true);
                let _ = ReleaseCapture();
                with(|a| a.releasing = false);
                let (x, y) = at();
                with(|a| a.mouse_up(x, y));
                return done;
            }
            WM_CAPTURECHANGED => {
                with(|a| {
                    if l.0 != hwnd.0 as isize && !a.releasing {
                        a.pressed = Hit::None;
                        a.drag_pos = None;
                    }
                });
                return done;
            }
            WM_MOUSEWHEEL => {
                let (x, y) = point(l);
                let mut p = POINT { x, y };
                let _ = ScreenToClient(hwnd, &mut p);
                let y = p.y as f32 / scale();
                let notches = (w.0 >> 16) as i16 as f32 / 120.0;
                with(|a| a.wheel(y, notches));
                return done;
            }
            WM_KEYDOWN => {
                if with(|a| a.key(VIRTUAL_KEY(w.0 as u16))) == Some(true) {
                    return done;
                }
            }
            WM_RBUTTONUP => {
                let (x, y) = at();
                with(|a| a.right_click(x, y));
                return done;
            }
            // Пустое место шапки Windows считает заголовком окна; вместо системного меню показываем своё.
            WM_NCRBUTTONDOWN if w.0 as u32 == HTCAPTION => return done,
            WM_NCRBUTTONUP if w.0 as u32 == HTCAPTION => {
                with(|a| a.right_click(0.0, 0.0));
                return done;
            }
            WM_MEDIA => {
                with(|a| Button::from(w.0).map(|b| a.button_pressed(b)));
                return done;
            }
            WM_TIMER if w.0 == PANEL => {
                let _ = KillTimer(Some(hwnd), PANEL);
                with(|a| a.panel());
                return done;
            }
            WM_APPCOMMAND => {
                let handled = with(|a| {
                    // APPCOMMAND_MEDIA_PLAY_PAUSE, _NEXTTRACK, _PREVIOUSTRACK
                    match (l.0 >> 16) as u32 & 0xfff {
                        14 => a.toggle_play(),
                        11 => a.step(a.next()),
                        12 => a.step(a.prev()),
                        _ => return false,
                    }
                    true
                });
                if handled == Some(true) {
                    return LRESULT(1);
                }
            }
            WM_TIMER if w.0 == TICK => {
                with(|a| a.redraw());
                return done;
            }
            WM_AUDIO => {
                with(|a| a.poll());
                return done;
            }
            WM_OPEN => {
                let paths = *Box::from_raw(l.0 as *mut Vec<PathBuf>);
                with(|a| a.open(Mode::from(w.0), paths));
                return done;
            }
            WM_SCAN => {
                let found = *Box::from_raw(l.0 as *mut Found);
                with(|a| {
                    if a.scan as usize == w.0 {
                        a.scanning = false;
                        a.found(found);
                    }
                });
                return done;
            }
            WM_KEPT => {
                let path = *Box::from_raw(l.0 as *mut PathBuf);
                with(|a| {
                    if w.0 != 0 && !a.is_starred(&path) {
                        a.toggle_star(&path);
                    }
                    let explicit = std::mem::replace(&mut a.lists[MAIN].explicit, true);
                    a.lists[MAIN].add(vec![path], true);
                    a.lists[MAIN].explicit = explicit;
                    a.changed();
                });
                return done;
            }
            WM_LENGTH => {
                let (path, length) = *Box::from_raw(l.0 as *mut (PathBuf, f64));
                with(|a| a.got_length(&path, length));
                return done;
            }
            WM_COPYDATA => {
                let (mut mode, paths) = shell::received(l);
                if mode == Mode::Open {
                    // Программа, не знающая быстрого пути, запускает плеер на каждый файл отдельно.
                    // Файлы, пришедшие подряд, — это одно выделение.
                    let again = with(|a| a.last_forward.replace(Instant::now())).flatten();
                    if again.is_some_and(|t| t.elapsed() < Duration::from_millis(300)) {
                        mode = Mode::Add;
                    }
                }
                shell::post(hwnd, mode, paths);
                return LRESULT(1);
            }
            WM_TRAY => {
                match l.0 as u32 {
                    WM_LBUTTONUP => drop(with(|a| a.open(Mode::Show, Vec::new()))),
                    WM_RBUTTONUP => drop(with(|a| a.effects.push(Effect::Menu))),
                    _ => {}
                }
                return done;
            }
            WM_CLOSE => {
                with(|a| a.close());
                return done;
            }
            WM_DESTROY => {
                tray_icon(hwnd, NIM_DELETE);
                PostQuitMessage(0);
                return done;
            }
            _ if msg as isize == TASKBAR.load(Ordering::Relaxed) => tray_icon(hwnd, NIM_ADD),
            _ => {}
        }
        DefWindowProcW(hwnd, msg, w, l)
    }
}
