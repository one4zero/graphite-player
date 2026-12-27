//! Медиаклавиши и панель звука Windows: работают, даже когда плеер свёрнут или активна другая программа.

use windows::Foundation::TypedEventHandler;
use windows::Media::*;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::core::{HSTRING, Result, factory};

use crate::audio::Status;

/// Окну: нажата кнопка. wparam — `Button`.
pub const WM_MEDIA: u32 = WM_APP + 6;

#[derive(Clone, Copy, PartialEq, Debug)]
#[repr(usize)]
pub enum Button {
    Play = 0,
    Pause = 1,
    Next = 2,
    Prev = 3,
    Stop = 4,
}

impl Button {
    pub fn from(v: usize) -> Option<Button> {
        [Button::Play, Button::Pause, Button::Next, Button::Prev, Button::Stop].get(v).copied()
    }
}

pub struct Media(SystemMediaTransportControls);

impl Media {
    pub fn new(hwnd: HWND) -> Result<Media> {
        let interop = factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
        let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd) }?;
        controls.SetIsPlayEnabled(true)?;
        controls.SetIsPauseEnabled(true)?;
        controls.SetIsStopEnabled(true)?;
        let hwnd = hwnd.0 as isize;
        controls.ButtonPressed(&TypedEventHandler::new(
            move |_, args: windows::core::Ref<SystemMediaTransportControlsButtonPressedEventArgs>| {
                let button = match args.ok()?.Button()? {
                    SystemMediaTransportControlsButton::Play => Button::Play,
                    SystemMediaTransportControlsButton::Pause => Button::Pause,
                    SystemMediaTransportControlsButton::Next => Button::Next,
                    SystemMediaTransportControlsButton::Previous => Button::Prev,
                    SystemMediaTransportControlsButton::Stop => Button::Stop,
                    _ => return Ok(()),
                };
                unsafe { PostMessageW(Some(HWND(hwnd as _)), WM_MEDIA, WPARAM(button as usize), LPARAM(0)) }
            },
        ))?;
        Ok(Media(controls))
    }

    pub fn update(&self, status: Status, title: &str, prev: bool, next: bool) -> Result<()> {
        let c = &self.0;
        if status == Status::Idle {
            // Плеер убран в трей: медиаклавиши снова достаются другим программам.
            return c.SetIsEnabled(false);
        }
        c.SetIsEnabled(true)?;
        c.SetIsPreviousEnabled(prev)?;
        c.SetIsNextEnabled(next)?;
        c.SetPlaybackStatus(match status {
            Status::Playing => MediaPlaybackStatus::Playing,
            Status::Paused => MediaPlaybackStatus::Paused,
            _ => MediaPlaybackStatus::Stopped,
        })?;
        let show = c.DisplayUpdater()?;
        show.SetType(MediaPlaybackType::Music)?;
        show.MusicProperties()?.SetTitle(&HSTRING::from(title))?;
        show.Update()
    }
}
