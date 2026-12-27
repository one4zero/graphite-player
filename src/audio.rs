//! Звуковой движок: один поток, WASAPI в общем режиме. Частоту приводит к устройству сама Windows.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU32, AtomicU64, Ordering::*};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, PROPERTYKEY, WPARAM};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{PCWSTR, Result as WinResult, implement};

use crate::decode::Source;
use crate::stretch::Stretch;
use crate::trace;

/// Сообщение окну: состояние движка изменилось.
pub const WM_AUDIO: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

/// Запас звука в буфере устройства: переживает паузы диска, но не мешает мгновенной смене файла.
const BUFFER: i64 = 400 * 10_000;
/// Сколько звука нужно, чтобы начать воспроизведение.
const PREROLL_MS: u32 = 40;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Status {
    Idle,
    Playing,
    Paused,
    Ended,
    Error,
}

pub enum Cmd {
    /// Файл и его порядковый номер: по номеру окно отличает свежие события от запоздавших.
    Play(PathBuf, u32),
    Toggle,
    Seek(f64),
    Volume(f32),
    Speed(f32),
    /// Остановиться, закрыть файл и сообщить об этом: дальше его можно удалять.
    Release(Sender<()>),
    Stop,
}

#[derive(Default)]
struct Shared {
    status: AtomicU8,
    /// Номер файла, к которому относится `status`.
    track: AtomicU32,
    pos: AtomicU64,
    duration: AtomicU64,
    volume: AtomicU32,
    hwnd: AtomicIsize,
    device_changed: AtomicBool,
    error: Mutex<String>,
}

/// Снимок состояния для интерфейса.
pub struct State {
    pub status: Status,
    pub track: u32,
    pub pos: f64,
    pub duration: f64,
    pub volume: f32,
}

#[derive(Clone)]
struct Event(Arc<EventHandle>);
struct EventHandle(HANDLE);
unsafe impl Send for EventHandle {}
unsafe impl Sync for EventHandle {}

impl Event {
    fn new() -> Event {
        Event(Arc::new(EventHandle(unsafe { CreateEventW(None, false, false, None) }.expect("событие"))))
    }
    fn set(&self) {
        let _ = unsafe { SetEvent(self.0.0) };
    }
    fn wait(&self, ms: u32) {
        unsafe { WaitForSingleObject(self.0.0, ms) };
    }
}

impl Drop for EventHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub struct Engine {
    tx: Sender<Cmd>,
    event: Event,
    shared: Arc<Shared>,
}

impl Engine {
    /// `first` начинает открываться одновременно с подключением к звуковому устройству.
    pub fn start(first: Option<(PathBuf, u32)>) -> Engine {
        let (tx, rx) = channel();
        let event = Event::new();
        let shared = Arc::new(Shared::default());
        shared.volume.store(1f32.to_bits(), Relaxed);
        if let Some((_, track)) = &first {
            shared.track.store(*track, Relaxed);
            shared.status.store(Status::Playing as u8, Relaxed);
        }
        let worker = Worker { rx, event: event.clone(), shared: shared.clone(), out: None, src: None, rate: 48_000, base: 0.0, speed: 1.0, playing: false };
        std::thread::spawn(move || worker.run(first));
        Engine { tx, event, shared }
    }

    /// Останавливает звук и ждёт, пока файл будет закрыт.
    pub fn release(&self) {
        let (tx, rx) = channel();
        self.send(Cmd::Release(tx));
        let _ = rx.recv_timeout(Duration::from_millis(1500));
    }

    pub fn attach(&self, hwnd: HWND) {
        self.shared.hwnd.store(hwnd.0 as isize, Release);
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
        self.event.set();
    }

    pub fn state(&self) -> State {
        let s = &self.shared;
        let status = match s.status.load(Acquire) {
            1 => Status::Playing,
            2 => Status::Paused,
            3 => Status::Ended,
            4 => Status::Error,
            _ => Status::Idle,
        };
        State {
            status,
            track: s.track.load(Acquire),
            pos: f64::from_bits(s.pos.load(Relaxed)),
            duration: f64::from_bits(s.duration.load(Relaxed)),
            volume: f32::from_bits(s.volume.load(Relaxed)),
        }
    }

    pub fn error(&self) -> String {
        self.shared.error.lock().unwrap().clone()
    }
}

struct Output {
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    volume: ISimpleAudioVolume,
    frames: u32,
    rate: u32,
}

impl Output {
    fn open(devices: &IMMDeviceEnumerator, rate: u32, event: HANDLE) -> WinResult<Output> {
        unsafe {
            let device = devices.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = WAVEFORMATEX {
                wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
                nChannels: 2,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER, 0, &format, None)?;
            client.SetEventHandle(event)?;
            Ok(Output {
                render: client.GetService()?,
                clock: client.GetService()?,
                volume: client.GetService()?,
                frames: client.GetBufferSize()?,
                client,
                rate,
            })
        }
    }

    /// Секунды, реально отданные устройству с момента последнего сброса.
    fn played(&self) -> f64 {
        unsafe {
            let mut pos = 0;
            match (self.clock.GetFrequency(), self.clock.GetPosition(&mut pos, None)) {
                (Ok(f), Ok(())) if f > 0 => pos as f64 / f as f64,
                _ => 0.0,
            }
        }
    }

    fn reset(&self) {
        unsafe {
            let _ = self.client.Stop();
            let _ = self.client.Reset();
        }
    }
}

// Устройство открывается и используется только внутри звукового потока.
unsafe impl Send for Output {}

struct Worker {
    rx: Receiver<Cmd>,
    event: Event,
    shared: Arc<Shared>,
    out: Option<Output>,
    src: Option<Track>,
    rate: u32,
    /// Позиция в файле, с которой устройство начало отсчёт.
    base: f64,
    speed: f32,
    playing: bool,
}

struct Track {
    source: Source,
    eof: bool,
    stretch: Option<Stretch>,
    /// Готово к отправке в устройство.
    ready: Vec<f32>,
    /// Когда весь звук ушёл из буфера; даём устройству договорить хвост.
    drained: Option<Instant>,
}

impl Worker {
    fn run(mut self, first: Option<(PathBuf, u32)>) {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let opening = first.map(|(path, track)| {
            let job = std::thread::spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                Source::open(&path)
            });
            (job, track)
        });
        let devices: IMMDeviceEnumerator = match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(d) => d,
            Err(_) => return self.fail("Звуковая подсистема Windows недоступна"),
        };
        let watcher: IMMNotificationClient = DeviceWatcher { shared: self.shared.clone(), event: self.event.clone() }.into();
        if let Some((job, track)) = opening {
            let opened = job.join().unwrap_or_else(|_| Err("Не удалось прочитать файл".into()));
            self.begin(&devices, opened, track);
        } else {
            // Прогрев: первый же звук запустится без загрузки драйвера.
            self.out = Output::open(&devices, self.rate, self.event.0.0).ok();
            self.read_volume();
        }
        unsafe {
            let _ = devices.RegisterEndpointNotificationCallback(&watcher);
        }

        loop {
            // Без звука поток спит, пока его не разбудит команда или смена устройства.
            self.event.wait(if self.playing { 100 } else { INFINITE });
            loop {
                match self.rx.try_recv() {
                    Ok(cmd) => self.handle(&devices, cmd),
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(_) => return,
                }
            }
            if self.shared.device_changed.swap(false, AcqRel) {
                self.reopen(&devices);
            }
            if self.playing {
                self.pump(&devices);
            }
        }
    }

    fn handle(&mut self, devices: &IMMDeviceEnumerator, cmd: Cmd) {
        match cmd {
            Cmd::Play(path, track) => {
                trace("cmd");
                self.halt();
                self.src = None;
                self.shared.track.store(track, Release);
                let opened = Source::open(&path);
                trace("decoded");
                self.begin(devices, opened, track);
            }
            Cmd::Toggle => match (self.playing, &self.src) {
                (true, _) => {
                    self.playing = false;
                    if let Some(out) = &self.out {
                        let _ = unsafe { out.client.Stop() };
                    }
                    self.publish(Status::Paused);
                }
                (false, Some(t)) if t.eof && t.drained.is_some() => self.seek(devices, 0.0, true),
                (false, Some(_)) => self.resume(devices),
                _ => {}
            },
            Cmd::Seek(secs) => {
                let resume = self.playing || self.src.as_ref().is_some_and(|t| t.drained.is_some());
                self.seek(devices, secs, resume);
            }
            Cmd::Volume(v) => {
                self.shared.volume.store(v.to_bits(), Relaxed);
                if let Some(out) = &self.out {
                    let _ = unsafe { out.volume.SetMasterVolume(v, std::ptr::null()) };
                }
            }
            Cmd::Speed(speed) => {
                self.speed = speed;
                // Перемотка на то же место: иначе новая скорость слышна только после старого буфера.
                if self.src.as_ref().is_some_and(|t| t.drained.is_none()) {
                    self.seek(devices, f64::from_bits(self.shared.pos.load(Relaxed)), self.playing);
                }
            }
            Cmd::Stop => self.stop(),
            Cmd::Release(done) => {
                self.stop();
                let _ = done.send(());
            }
        }
    }

    fn begin(&mut self, devices: &IMMDeviceEnumerator, opened: Result<Source, String>, track: u32) {
        self.shared.track.store(track, Release);
        self.base = 0.0;
        self.shared.pos.store(0f64.to_bits(), Relaxed);
        match opened {
            Ok(source) => {
                self.shared.duration.store(source.duration.unwrap_or(0.0).to_bits(), Relaxed);
                self.rate = source.rate;
                self.src = Some(Track { source, eof: false, stretch: self.stretch(), ready: Vec::new(), drained: None });
                self.resume(devices);
            }
            Err(e) => {
                self.shared.duration.store(0f64.to_bits(), Relaxed);
                self.fail(&e);
            }
        }
    }

    fn stretch(&self) -> Option<Stretch> {
        (self.speed != 1.0).then(|| Stretch::new(self.speed, self.rate))
    }

    /// Запускает устройство с текущего места; при необходимости подключает его заново.
    fn resume(&mut self, devices: &IMMDeviceEnumerator) {
        for _ in 0..2 {
            if self.out.as_ref().is_none_or(|o| o.rate != self.rate) {
                self.out = None;
                match Output::open(devices, self.rate, self.event.0.0) {
                    Ok(out) => self.out = Some(out),
                    Err(_) => return self.fail("Нет устройства вывода звука"),
                }
                self.read_volume();
            }
            let started = self.fill(PREROLL_MS).and_then(|()| unsafe { self.out.as_ref().unwrap().client.Start() });
            if started.is_ok() {
                trace("start");
                self.playing = true;
                self.publish(Status::Playing);
                let _ = self.fill(u32::MAX);
                return;
            }
            self.out = None;
        }
        self.fail("Устройство вывода не отвечает");
    }

    fn seek(&mut self, devices: &IMMDeviceEnumerator, secs: f64, resume: bool) {
        let stretch = self.stretch();
        let Some(t) = &mut self.src else { return };
        let end = t.source.duration.unwrap_or(f64::MAX);
        let secs = secs.clamp(0.0, (end - 0.02).max(0.0));
        self.playing = false;
        if let Some(out) = &self.out {
            out.reset();
        }
        t.eof = t.source.seek(secs).is_err();
        t.stretch = stretch;
        t.ready.clear();
        t.drained = None;
        self.base = secs;
        self.shared.pos.store(secs.to_bits(), Relaxed);
        if resume {
            self.resume(devices);
        } else {
            self.publish(Status::Paused);
        }
    }

    /// Устройство сменилось или пропало: продолжаем на новом с того же места.
    fn reopen(&mut self, devices: &IMMDeviceEnumerator) {
        let was_playing = self.playing;
        let pos = f64::from_bits(self.shared.pos.load(Relaxed));
        self.playing = false;
        if let Some(out) = self.out.take() {
            out.reset();
        }
        if self.src.as_ref().is_some_and(|t| t.drained.is_none()) {
            self.seek(devices, pos, was_playing);
        }
    }

    fn pump(&mut self, devices: &IMMDeviceEnumerator) {
        if self.fill(u32::MAX).is_err() {
            return self.reopen(devices);
        }
        let (Some(out), Some(t)) = (&self.out, &mut self.src) else { return };
        let mut pos = self.base + out.played() * self.speed as f64;
        if let Some(d) = t.source.duration {
            pos = pos.min(d);
        }
        self.shared.pos.store(pos.to_bits(), Relaxed);
        if t.eof && t.ready.is_empty() && t.source.pending.is_empty() && unsafe { out.client.GetCurrentPadding() }.unwrap_or(0) == 0 {
            let since = *t.drained.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_millis(40) {
                self.halt();
                if let Some(d) = self.src.as_ref().and_then(|t| t.source.duration) {
                    self.shared.pos.store(d.to_bits(), Relaxed);
                }
                self.publish(Status::Ended);
            }
        }
    }

    /// Доливает буфер устройства, но не более `limit_ms` миллисекунд за вызов.
    fn fill(&mut self, limit_ms: u32) -> WinResult<()> {
        let (Some(out), Some(t)) = (&self.out, &mut self.src) else { return Ok(()) };
        unsafe {
            let room = out.frames - out.client.GetCurrentPadding()?.min(out.frames);
            let limit = (limit_ms as u64 * out.rate as u64 / 1000).min(room as u64) as usize;
            while t.ready.len() / 2 < limit && !(t.eof && t.source.pending.is_empty()) {
                if !t.eof && (t.stretch.is_some() || t.source.pending.is_empty()) {
                    t.eof = !t.source.decode_more().unwrap_or(false);
                }
                match &mut t.stretch {
                    Some(s) => {
                        s.run(&mut t.source.pending, t.eof, &mut t.ready);
                    }
                    None => t.ready.append(&mut t.source.pending),
                }
            }
            let frames = limit.min(t.ready.len() / 2);
            if frames > 0 {
                let data = out.render.GetBuffer(frames as u32)? as *mut f32;
                std::ptr::copy_nonoverlapping(t.ready.as_ptr(), data, frames * 2);
                out.render.ReleaseBuffer(frames as u32, 0)?;
                t.ready.drain(..frames * 2);
            }
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.halt();
        self.src = None;
        self.publish(Status::Idle);
    }

    fn halt(&mut self) {
        self.playing = false;
        if let Some(out) = &self.out {
            out.reset();
        }
    }

    /// Громкость приложения помнит сама Windows (микшер), здесь она только читается.
    fn read_volume(&self) {
        if let Some(v) = self.out.as_ref().and_then(|o| unsafe { o.volume.GetMasterVolume() }.ok()) {
            self.shared.volume.store(v.to_bits(), Relaxed);
        }
    }

    fn fail(&mut self, text: &str) {
        self.halt();
        *self.shared.error.lock().unwrap() = text.to_string();
        self.publish(Status::Error);
    }

    fn publish(&self, status: Status) {
        self.shared.status.store(status as u8, Release);
        trace(&format!(
            "{status:?} {} {:.2}",
            self.shared.track.load(Relaxed),
            f64::from_bits(self.shared.pos.load(Relaxed))
        ));
        let hwnd = self.shared.hwnd.load(Acquire);
        if hwnd != 0 {
            let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_AUDIO, WPARAM(0), LPARAM(0)) };
        }
    }
}

#[implement(IMMNotificationClient)]
struct DeviceWatcher {
    shared: Arc<Shared>,
    event: Event,
}

impl IMMNotificationClient_Impl for DeviceWatcher_Impl {
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> WinResult<()> {
        if flow == eRender && role == eMultimedia {
            self.shared.device_changed.store(true, Release);
            self.event.set();
        }
        Ok(())
    }
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> WinResult<()> {
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> WinResult<()> {
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> WinResult<()> {
        Ok(())
    }
}
