#![windows_subsystem = "windows"]

mod audio;
mod decode;
mod list;
mod media;
mod shell;
mod stretch;
mod ui;

use std::path::PathBuf;

use shell::Mode;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
use windows::Win32::System::Ole::OleInitialize;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
use windows::core::HSTRING;

fn main() {
    trace("main");
    let (mut tray, mut mode, mut paths) = (false, Mode::Open, Vec::<PathBuf>::new());
    for arg in std::env::args_os().skip(1) {
        match arg.to_str().map(str::to_ascii_lowercase).as_deref() {
            Some("--install") => {
                if let Err(e) = shell::install() {
                    unsafe { MessageBoxW(None, &HSTRING::from(e), &HSTRING::from(shell::APP_NAME), MB_ICONERROR) };
                    std::process::exit(1);
                }
                return;
            }
            Some("--uninstall") => return shell::uninstall(),
            Some("--quit") => mode = Mode::Quit,
            Some("--add") => mode = Mode::Add,
            // -Embedding: плеер запустила сама Windows, чтобы передать ему файлы.
            Some("--tray" | "-embedding" | "/embedding") => tray = true,
            _ => paths.extend(std::path::absolute(&arg)),
        }
    }

    // Держим мьютекс до конца процесса. Если он занят, плеер уже работает: отдаём файлы ему.
    // Окна может не быть — первый экземпляр ещё запускается или уже закрывается; тогда пробуем снова.
    let ask = if paths.is_empty() && mode == Mode::Open { Mode::Show } else { mode };
    for _ in 0..250 {
        let mutex = unsafe { CreateMutexW(None, false, &HSTRING::from(format!("Local\\{}Instance", shell::profile()))) };
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            break;
        }
        let handled = if tray { shell::is_running() } else { shell::forward(ask, &paths) };
        if handled {
            return;
        }
        if let Ok(mutex) = mutex {
            let _ = unsafe { CloseHandle(mutex) };
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if mode == Mode::Quit {
        return;
    }

    // Звук запускается раньше, чем создаётся окно.
    let first = match &paths[..] {
        [one] if list::is_audio(one) => Some(one.clone()),
        _ => None,
    };
    let engine = audio::Engine::start(first.clone().map(|p| (p, 1)));
    let _ = unsafe { OleInitialize(None) };
    ui::run(engine, first, paths, mode, tray);
}

/// Замер скорости: при заданной переменной GRAPHITE_TRACE пишет туда время событий (100 нс, FILETIME).
pub fn trace(what: &str) {
    use std::io::Write;
    use std::sync::OnceLock;
    static FILE: OnceLock<Option<std::fs::File>> = OnceLock::new();
    let file = FILE.get_or_init(|| {
        let path = std::env::var_os("GRAPHITE_TRACE")?;
        std::fs::OpenOptions::new().create(true).append(true).open(path).ok()
    });
    if let Some(mut f) = file.as_ref() {
        let t = unsafe { windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime() };
        let t = (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
        let _ = f.write_all(format!("{t} {what}\n").as_bytes());
    }
}
