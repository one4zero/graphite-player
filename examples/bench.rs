//! Сравнение плееров: сколько проходит от «открыть файл» до появления звука.
//!
//! cargo run --release --example bench -- <ProgID> <процесс.exe> <cold|warm> <раз> <файл> [файл…]
//!
//! Файл открывается тем же вызовом, что и двойной клик (ShellExecuteEx с заданным типом файла).
//! Звук ловится снаружи, одинаково для всех: по индикатору уровня звуковой сессии процесса.
//! Каждый файл должен лежать в отдельной папке и длиться около секунды.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PCWSTR, w};

/// Полноэкранная игра или презентация: замер открывает окна и свернул бы её.
fn busy() -> bool {
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| [QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, QUNS_PRESENTATION_MODE].contains(&s))
}

/// Возвращает фокус окну, с которым работал человек.
fn give_back(before: HWND) {
    unsafe {
        let now = GetForegroundWindow();
        if now != before && !before.is_invalid() {
            let (me, other) = (GetCurrentThreadId(), GetWindowThreadProcessId(now, None));
            let _ = AttachThreadInput(me, other, true);
            let _ = SetForegroundWindow(before);
            let _ = AttachThreadInput(me, other, false);
        }
    }
}

fn pids(exe: &str) -> Vec<u32> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).unwrap();
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snap, &mut e).is_ok();
        while more {
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            if String::from_utf16_lossy(&e.szExeFile[..len]).eq_ignore_ascii_case(exe) {
                out.push(e.th32ProcessID);
            }
            more = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Уровень звука, который сейчас выдаёт процесс.
fn peak(manager: &IAudioSessionManager2, pids: &[u32]) -> f32 {
    unsafe {
        let Ok(list) = manager.GetSessionEnumerator() else { return 0.0 };
        (0..list.GetCount().unwrap_or(0))
            .filter_map(|i| {
                let session = list.GetSession(i).ok()?;
                let pid = session.cast::<IAudioSessionControl2>().ok()?.GetProcessId().ok()?;
                pids.contains(&pid).then(|| session.cast::<IAudioMeterInformation>().ok()?.GetPeakValue().ok())?
            })
            .fold(0.0, f32::max)
    }
}

fn open(progid: &HSTRING, file: &str) {
    let file = HSTRING::from(file);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_CLASSNAME | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("open"),
        lpFile: PCWSTR(file.as_ptr()),
        lpClass: PCWSTR(progid.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.expect("ShellExecuteEx");
}

fn memory(pids: &[u32]) -> (f64, f64) {
    let (mut private, mut working) = (0, 0);
    for pid in pids {
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, *pid) {
                let mut m = PROCESS_MEMORY_COUNTERS_EX::default();
                let _ = GetProcessMemoryInfo(h, &mut m as *mut _ as _, size_of_val(&m) as u32);
                private += m.PrivateUsage;
                working += m.WorkingSetSize;
                let _ = CloseHandle(h);
            }
        }
    }
    (private as f64 / 1048576.0, working as f64 / 1048576.0)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [progid, exe, mode, runs, files @ ..] = &args[..] else { panic!("см. описание в начале файла") };
    let progid = HSTRING::from(progid.as_str());
    let runs: usize = runs.parse().unwrap();
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).unwrap();
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
        let device = devices.GetDefaultAudioEndpoint(eRender, eMultimedia).unwrap();
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None).unwrap();
        let mut times = Vec::new();
        // Первый запуск — разминка, в расчёт не идёт.
        for run in 0..=runs {
            if mode == "cold" {
                let _ = std::process::Command::new("taskkill").args(["/F", "/IM", exe]).output();
                while !pids(exe).is_empty() {
                    std::thread::sleep(Duration::from_millis(20));
                }
                std::thread::sleep(Duration::from_millis(700));
            }
            if busy() {
                println!("  остановлено: на экране полноэкранная программа");
                break;
            }
            let before = GetForegroundWindow();
            let start = Instant::now();
            open(&progid, &files[run % files.len()]);
            let mut known = pids(exe);
            let heard = loop {
                if peak(&manager, &known) > 0.0005 {
                    break Some(start.elapsed().as_secs_f64() * 1000.0);
                }
                if start.elapsed() > Duration::from_secs(10) {
                    break None;
                }
                if known.is_empty() || start.elapsed().as_millis() % 50 == 0 {
                    known = pids(exe);
                }
                std::thread::yield_now();
            };
            give_back(before);
            match heard {
                Some(ms) if run > 0 => times.push(ms),
                None => println!("  запуск {run}: звука нет за 10 с"),
                _ => {}
            }
            // Ждём полной тишины, чтобы следующий замер не поймал хвост этого звука.
            let mut quiet = Instant::now();
            while quiet.elapsed() < Duration::from_millis(400) {
                if peak(&manager, &known) > 0.0 {
                    quiet = Instant::now();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        times.sort_by(f64::total_cmp);
        let (private, working) = memory(&pids(exe));
        if let (Some(min), Some(max)) = (times.first(), times.last()) {
            let median = times[times.len() / 2];
            println!("{exe} {mode}: медиана {median:.0} мс, от {min:.0} до {max:.0}, замеров {}; память {private:.0} МБ своей, {working:.0} МБ всего", times.len());
        }
    }
}
