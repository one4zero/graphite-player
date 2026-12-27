//! Связь с Windows: приём файлов от Проводника, единственный экземпляр, регистрация в системе.

use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Ole::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

use crate::list::EXTS;
use crate::trace;

pub const APP_NAME: &str = "Плеер";
const SETTINGS: &str = "Software\\GraphitePlayer";

/// Окну: открыть файлы. wparam — `Mode`, lparam — `Box<Vec<PathBuf>>`.
pub const WM_OPEN: u32 = WM_APP + 2;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(usize)]
pub enum Mode {
    Open = 0,
    Add = 1,
    Show = 2,
    Quit = 3,
    /// Файлы бросили в окно или выбрали кнопкой: они идут в тот раздел, который открыт.
    Here = 4,
}

impl Mode {
    pub fn from(v: usize) -> Mode {
        [Mode::Open, Mode::Add, Mode::Show, Mode::Quit, Mode::Here].get(v).copied().unwrap_or(Mode::Show)
    }
}

/// Имя, под которым живут настройки. GRAPHITE_PROFILE даёт для проверок отдельную копию плеера,
/// которая не трогает ни установленную, ни Проводник.
pub fn profile() -> String {
    match std::env::var("GRAPHITE_PROFILE") {
        Ok(name) if !name.is_empty() => format!("GraphitePlayer-{name}"),
        _ => "GraphitePlayer".into(),
    }
}

/// Имя класса окна: по нему второй экземпляр находит первый.
pub fn class() -> HSTRING {
    HSTRING::from(format!("{}Window", profile()))
}

pub fn is_test() -> bool {
    std::env::var_os("GRAPHITE_PROFILE").is_some_and(|v| !v.is_empty())
}

pub fn setting(name: &str) -> Option<u32> {
    reg_get_u32(&format!("Software\\{}", profile()), name)
}

pub fn set_setting(name: &str, value: u32) {
    reg_set_u32(&format!("Software\\{}", profile()), name, value);
}

pub fn favorites_file() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_default();
    base.join(profile()).join("favorites.txt")
}

// ---------- Действия с файлом ----------

/// Открывает папку в Проводнике и выделяет файл.
pub fn reveal(path: &Path) {
    let path = HSTRING::from(path);
    // Проводник может отвечать долго, окно плеера его не ждёт.
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mut id = std::ptr::null_mut();
        if SHParseDisplayName(&path, None, &mut id, 0, None).is_ok() {
            let _ = SHOpenFolderAndSelectItems(id, None, 0);
            CoTaskMemFree(Some(id as _));
        }
    });
}

/// Кладёт сам файл в буфер обмена: дальше его можно вставить в папку или в чат.
pub fn copy_file(path: &Path) -> Result<()> {
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None)?;
        let data: IDataObject = item.BindToHandler(None, &BHID_DataObject)?;
        OleSetClipboard(&data)?;
        OleFlushClipboard()
    }
}

/// Удаляет файл в корзину. Если корзины на диске нет, Windows переспросит. `true` — файла больше нет.
pub fn recycle(hwnd: HWND, path: &Path) -> bool {
    let run = || -> Result<()> {
        unsafe {
            let job: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
            job.SetOwnerWindow(hwnd)?;
            job.SetOperationFlags(FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOFX_RECYCLEONDELETE)?;
            let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None)?;
            job.DeleteItem(&item, None)?;
            job.PerformOperations()
        }
    };
    let _ = run();
    matches!(path.try_exists(), Ok(false))
}

// ---------- Приём файлов ----------

const CLSID_OPEN: GUID = GUID::from_u128(0x6f0b6a52_7f0e_4d7c_9a35_2d1c8e4b7a10);
const CLSID_ADD: GUID = GUID::from_u128(0x6f0b6a52_7f0e_4d7c_9a35_2d1c8e4b7a11);

/// Один и тот же приёмник обслуживает двойной клик, пункты меню Проводника и перетаскивание в окно.
#[implement(IDropTarget)]
struct Target {
    /// HWND числом: COM-объекты обязаны быть потокобезопасными.
    hwnd: isize,
    mode: Mode,
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, _: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { *effect = DROPEFFECT_COPY };
        Ok(())
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        unsafe { *effect = DROPEFFECT_COPY };
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        Ok(())
    }
    fn Drop(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        trace("drop");
        unsafe { *effect = DROPEFFECT_COPY };
        post(HWND(self.hwnd as _), self.mode, unsafe { dropped(data.ok()?) }?);
        Ok(())
    }
}

pub fn post(hwnd: HWND, mode: Mode, paths: Vec<PathBuf>) {
    let data = Box::into_raw(Box::new(paths));
    if unsafe { PostMessageW(Some(hwnd), WM_OPEN, WPARAM(mode as usize), LPARAM(data as isize)) }.is_err() {
        drop(unsafe { Box::from_raw(data) });
    }
}

unsafe fn dropped(data: &IDataObject) -> Result<Vec<PathBuf>> {
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    unsafe {
        let mut medium = data.GetData(&format)?;
        let drop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let paths = (0..count)
            .map(|i| {
                let mut buf = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
                let len = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                PathBuf::from(HSTRING::from_wide(&buf[..len]).to_os_string())
            })
            .collect();
        ReleaseStgMedium(&mut medium);
        Ok(paths)
    }
}

#[implement(IClassFactory)]
struct Factory {
    hwnd: isize,
    mode: Mode,
}

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(&self, outer: Ref<IUnknown>, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let target: IDropTarget = Target { hwnd: self.hwnd, mode: self.mode }.into();
        unsafe { target.query(iid, out).ok() }
    }
    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

/// После этого Проводник отдаёт файлы прямо в работающий плеер, не запуская новых процессов.
pub fn serve(hwnd: HWND) {
    if is_test() {
        return;
    }
    for (clsid, mode) in [(CLSID_OPEN, Mode::Open), (CLSID_ADD, Mode::Add)] {
        let factory: IClassFactory = Factory { hwnd: hwnd.0 as isize, mode }.into();
        let _ = unsafe { CoRegisterClassObject(&clsid, &factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE) };
    }
}

pub fn accept_drops(hwnd: HWND) {
    let target: IDropTarget = Target { hwnd: hwnd.0 as isize, mode: Mode::Here }.into();
    let _ = unsafe { RegisterDragDrop(hwnd, &target) };
}

// ---------- Единственный экземпляр ----------

pub fn is_running() -> bool {
    unsafe { FindWindowW(&class(), None) }.is_ok()
}

/// Передаёт файлы уже запущенному плееру. `false` — его окна сейчас нет.
pub fn forward(mode: Mode, paths: &[PathBuf]) -> bool {
    let mut text: Vec<u16> = Vec::new();
    for p in paths {
        text.extend_from_slice(&HSTRING::from(p.as_path()));
        text.push(0);
    }
    unsafe {
        let Ok(hwnd) = FindWindowW(&class(), None) else { return false };
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let _ = AllowSetForegroundWindow(pid);
        let data = COPYDATASTRUCT {
            dwData: mode as usize,
            cbData: (text.len() * 2) as u32,
            lpData: text.as_mut_ptr() as *mut c_void,
        };
        let process = OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok().filter(|_| mode == Mode::Quit);
        SendMessageTimeoutW(hwnd, WM_COPYDATA, WPARAM(0), LPARAM(&data as *const _ as isize), SMTO_ABORTIFHUNG, 3000, None);
        if let Some(process) = process {
            // Возвращаемся, только когда плеер действительно вышел: его файл свободен, можно запускать новый.
            WaitForSingleObject(process, 5000);
            let _ = CloseHandle(process);
        }
        true
    }
}

pub fn received(lparam: LPARAM) -> (Mode, Vec<PathBuf>) {
    unsafe {
        let data = &*(lparam.0 as *const COPYDATASTRUCT);
        let text: &[u16] = if data.cbData < 2 || data.lpData.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(data.lpData as *const u16, data.cbData as usize / 2)
        };
        let paths = text
            .split(|c| *c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| PathBuf::from(HSTRING::from_wide(s).to_os_string()))
            .collect();
        (Mode::from(data.dwData), paths)
    }
}

// ---------- Реестр ----------

fn reg_set(key: &str, name: &str, value: &str) {
    let data: Vec<u8> = value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    reg_write(key, name, REG_SZ, &data);
}

fn reg_set_u32(key: &str, name: &str, value: u32) {
    reg_write(key, name, REG_DWORD, &value.to_le_bytes());
}

fn reg_write(key: &str, name: &str, kind: REG_VALUE_TYPE, data: &[u8]) {
    unsafe {
        let mut h = HKEY::default();
        let opened = RegCreateKeyExW(HKEY_CURRENT_USER, &HSTRING::from(key), None, None, REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut h, None);
        if opened.is_ok() {
            let _ = RegSetValueExW(h, &HSTRING::from(name), None, kind, Some(data));
            let _ = RegCloseKey(h);
        }
    }
}

fn reg_get_u32(key: &str, name: &str) -> Option<u32> {
    let (mut v, mut len) = (0u32, 4u32);
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_DWORD, None, Some(&mut v as *mut _ as _), Some(&mut len))
    }
    .is_ok()
    .then_some(v)
}

fn reg_has(key: &str, name: &str) -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_SZ, None, None, None) }.is_ok()
}

fn reg_delete(key: &str, name: &str) {
    let _ = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name)) };
}

fn reg_delete_tree(key: &str) {
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
}

// ---------- Установка ----------

const PROGID: &str = "GraphitePlayer.Audio";
const CLASSES: &str = "Software\\Classes";
const RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_NAME: &str = "GraphitePlayer";

fn installed_exe() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    base.join("Programs").join("GraphitePlayer").join("player.exe")
}

pub fn autostart() -> bool {
    reg_has(RUN, RUN_NAME)
}

pub fn set_autostart(on: bool) {
    match std::env::current_exe() {
        Ok(exe) if on => reg_set(RUN, RUN_NAME, &format!("\"{}\" --tray", exe.display())),
        _ => reg_delete(RUN, RUN_NAME),
    }
}

/// Копирует плеер в профиль пользователя и регистрирует его. Права администратора не нужны.
pub fn install() -> std::result::Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = installed_exe();
    forward(Mode::Quit, &[]);
    if me != exe {
        std::fs::create_dir_all(exe.parent().unwrap()).map_err(|e| e.to_string())?;
        let mut copied = std::fs::copy(&me, &exe);
        if copied.is_err() {
            // Файл ещё занят. Перезаписать его нельзя, а переименовать Windows разрешает даже запущенный.
            let old = exe.with_extension("old");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&exe, &old);
            copied = std::fs::copy(&me, &exe);
        }
        copied.map_err(|e| format!("Не удалось скопировать плеер: {e}"))?;
    }
    let path = exe.display().to_string();
    let (open, add) = (format!("{{{CLSID_OPEN:?}}}"), format!("{{{CLSID_ADD:?}}}"));

    for clsid in [&open, &add] {
        reg_set(&format!("{CLASSES}\\CLSID\\{clsid}"), "", APP_NAME);
        reg_set(&format!("{CLASSES}\\CLSID\\{clsid}\\LocalServer32"), "", &format!("\"{path}\""));
    }

    // Тип файла: DropTarget — быстрый путь, command — запасной для программ, которые его не знают.
    let kind = format!("{CLASSES}\\{PROGID}");
    reg_set(&kind, "", "Звуковой файл");
    reg_set(&format!("{kind}\\DefaultIcon"), "", &format!("\"{path}\",0"));
    let verb = format!("{kind}\\shell\\open");
    reg_set(&verb, "MultiSelectModel", "Player");
    reg_set(&format!("{verb}\\command"), "", &format!("\"{path}\" \"%1\""));
    reg_set(&format!("{verb}\\DropTarget"), "CLSID", &open);

    let caps = format!("{SETTINGS}\\Capabilities");
    reg_set(&caps, "ApplicationName", APP_NAME);
    reg_set(&caps, "ApplicationDescription", "Быстрый плеер для звуков");
    reg_set(&caps, "ApplicationIcon", &format!("\"{path}\",0"));
    for ext in EXTS {
        reg_set(&format!("{caps}\\FileAssociations"), &format!(".{ext}"), PROGID);
        reg_set(&format!("{CLASSES}\\.{ext}\\OpenWithProgids"), PROGID, "");
        menu_item(&format!("SystemFileAssociations\\.{ext}\\shell\\GraphitePlayerAdd"), "Добавить в плейлист", &path, &add);
    }
    menu_item("Directory\\shell\\GraphitePlayerOpen", "Воспроизвести в плеере", &path, &open);
    menu_item("Directory\\shell\\GraphitePlayerAdd", "Добавить в плейлист", &path, &add);
    reg_set("Software\\RegisteredApplications", APP_NAME, &caps);
    reg_set(RUN, RUN_NAME, &format!("\"{path}\" --tray"));
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };

    std::process::Command::new(&exe).arg("--tray").spawn().map_err(|e| e.to_string())?;
    Ok(())
}

fn menu_item(key: &str, title: &str, exe: &str, clsid: &str) {
    let key = format!("{CLASSES}\\{key}");
    reg_set(&key, "MUIVerb", title);
    reg_set(&key, "Icon", &format!("\"{exe}\",0"));
    reg_set(&key, "MultiSelectModel", "Player");
    reg_set(&format!("{key}\\DropTarget"), "CLSID", clsid);
}

pub fn uninstall() {
    forward(Mode::Quit, &[]);
    for clsid in [CLSID_OPEN, CLSID_ADD] {
        reg_delete_tree(&format!("{CLASSES}\\CLSID\\{{{clsid:?}}}"));
    }
    reg_delete_tree(&format!("{CLASSES}\\{PROGID}"));
    for ext in EXTS {
        reg_delete(&format!("{CLASSES}\\.{ext}\\OpenWithProgids"), PROGID);
        reg_delete_tree(&format!("{CLASSES}\\SystemFileAssociations\\.{ext}\\shell\\GraphitePlayerAdd"));
    }
    reg_delete_tree(&format!("{CLASSES}\\Directory\\shell\\GraphitePlayerOpen"));
    reg_delete_tree(&format!("{CLASSES}\\Directory\\shell\\GraphitePlayerAdd"));
    reg_delete("Software\\RegisteredApplications", APP_NAME);
    reg_delete(RUN, RUN_NAME);
    reg_delete_tree(SETTINGS);
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None) };
    // Себя запущенный exe удалить не может; из другой папки — может.
    if std::env::current_exe().is_ok_and(|me| me != installed_exe()) {
        let _ = std::fs::remove_file(installed_exe());
        let _ = std::fs::remove_file(installed_exe().with_extension("old"));
        let _ = std::fs::remove_dir(installed_exe().parent().unwrap());
    }
}

/// Страница Windows, где человек назначает плеер по умолчанию: программам менять это запрещено.
pub fn open_default_apps() {
    let name: String = APP_NAME.bytes().map(|b| format!("%{b:02X}")).collect();
    let url = HSTRING::from(format!("ms-settings:defaultapps?registeredAppUser={name}"));
    unsafe { ShellExecuteW(None, w!("open"), &url, None, None, SW_SHOWNORMAL) };
}
