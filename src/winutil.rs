//! Small Win32 helpers shared by the rest of the app.

use crate::geom::RectI;
use std::path::PathBuf;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// "2026-12-21_21-55-24" in local time.
pub fn timestamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

pub fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

/// The double click speed from the Windows mouse settings.
pub fn double_click_time() -> std::time::Duration {
    std::time::Duration::from_millis(unsafe { GetDoubleClickTime() } as u64)
}

/// Visible bounds without the invisible resize border and shadow.
pub fn window_bounds(h: HWND) -> RectI {
    let mut r = RECT::default();
    unsafe {
        if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, size_of::<RECT>() as u32).is_err() {
            let _ = GetWindowRect(h, &mut r);
        }
    }
    RectI::new(r.left, r.top, r.right, r.bottom)
}

pub fn set_dwm_u32(h: HWND, attr: DWMWINDOWATTRIBUTE, v: u32) {
    unsafe {
        let _ = DwmSetWindowAttribute(h, attr, &v as *const u32 as *const _, 4);
    }
}

/// Dark title bar in the app's own background colour.
pub fn dark_caption(h: HWND, rgb: (u8, u8, u8)) {
    set_dwm_u32(h, DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
    let c = rgb.0 as u32 | (rgb.1 as u32) << 8 | (rgb.2 as u32) << 16;
    set_dwm_u32(h, DWMWA_CAPTION_COLOR, c);
}

pub fn round_corners(h: HWND) {
    set_dwm_u32(h, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND.0 as u32);
}

/// Keeps a floating helper window out of the taskbar and Alt+Tab, optionally without ever taking focus.
pub fn make_tool_window(h: HWND, no_activate: bool) {
    unsafe {
        let mut ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
        ex |= WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0;
        ex &= !WS_EX_APPWINDOW.0;
        if no_activate {
            ex |= WS_EX_NOACTIVATE.0;
        }
        SetWindowLongPtrW(h, GWL_EXSTYLE, ex as isize);
        let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED);
    }
}

pub fn exclude_from_capture(h: HWND) {
    unsafe {
        let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
    }
}

pub fn reg_get_dword(key: &str, value: &str) -> Option<u32> {
    let (mut out, mut size) = (0u32, 4u32);
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wide(key).as_ptr()),
            PCWSTR(wide(value).as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut out as *mut u32 as *mut _),
            Some(&mut size),
        )
    };
    rc.is_ok().then_some(out)
}

pub fn reg_set_dword(key: &str, value: &str, v: u32) -> Result<()> {
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wide(key).as_ptr()),
            PCWSTR(wide(value).as_ptr()),
            REG_DWORD.0,
            Some(&v as *const u32 as *const _),
            4,
        )
        .ok()
    }
}

pub fn reg_set_string(key: &str, value: &str, v: &str) -> Result<()> {
    let w = wide(v);
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            PCWSTR(wide(key).as_ptr()),
            PCWSTR(wide(value).as_ptr()),
            REG_SZ.0,
            Some(w.as_ptr() as *const _),
            (w.len() * 2) as u32,
        )
        .ok()
    }
}

/// Deletes a value. Succeeds when it was not there.
pub fn reg_delete(key: &str, value: &str) -> Result<()> {
    let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, PCWSTR(wide(key).as_ptr()), PCWSTR(wide(value).as_ptr())) };
    if rc == ERROR_FILE_NOT_FOUND { Ok(()) } else { rc.ok() }
}

/// Tells running programs that a keyboard setting changed.
pub fn broadcast_setting_change() {
    let name = wide("Control Panel\\Keyboard");
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(name.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            300,
            None,
        );
    }
}

pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("hdrsnap.exe"))
}

pub fn message_box(title: &str, text: &str) {
    unsafe {
        MessageBoxW(None, PCWSTR(wide(text).as_ptr()), PCWSTR(wide(title).as_ptr()), MB_OK | MB_ICONWARNING | MB_TOPMOST);
    }
}

/// Yes or no question. Yes is not the default.
pub fn ask(title: &str, text: &str) -> bool {
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(wide(text).as_ptr()),
            PCWSTR(wide(title).as_ptr()),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONQUESTION | MB_TOPMOST | MB_SETFOREGROUND,
        ) == IDYES
    }
}

/// Runs a file dialog on its own thread. A dialog on the interface thread would hold up everything else,
/// including new screenshots. `owner` is the window it belongs to.
pub fn dialog(
    owner: Option<HWND>,
    show: impl FnOnce(Option<HWND>) -> Option<PathBuf> + Send + 'static,
    done: impl FnOnce(PathBuf) + Send + 'static,
) {
    use windows::Win32::System::Com::*;
    let owner = owner.map(|h| h.0 as isize);
    std::thread::spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        }
        if let Some(p) = show(owner.map(|h| HWND(h as *mut _))) {
            done(p);
        }
        unsafe { CoUninitialize() };
    });
}

/// Asks where to save. None when the user cancels.
pub fn save_dialog(owner: Option<HWND>, name: &str, ext: &str) -> Option<PathBuf> {
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::*;
    unsafe {
        let d: IFileSaveDialog = CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let (label, spec) = (wide(&format!("{} image", ext.to_uppercase())), wide(&format!("*.{ext}")));
        d.SetFileTypes(&[COMDLG_FILTERSPEC { pszName: PCWSTR(label.as_ptr()), pszSpec: PCWSTR(spec.as_ptr()) }]).ok()?;
        d.SetDefaultExtension(PCWSTR(wide(ext).as_ptr())).ok()?;
        d.SetFileName(PCWSTR(wide(name).as_ptr())).ok()?;
        d.Show(owner).ok()?;
        shell_path(&d.GetResult().ok()?)
    }
}

pub fn folder_dialog(owner: Option<HWND>) -> Option<PathBuf> {
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::*;
    unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        d.SetOptions(d.GetOptions().ok()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        d.Show(owner).ok()?;
        shell_path(&d.GetResult().ok()?)
    }
}

unsafe fn shell_path(i: &windows::Win32::UI::Shell::IShellItem) -> Option<PathBuf> {
    use windows::Win32::UI::Shell::SIGDN_FILESYSPATH;
    unsafe {
        let p = i.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s.map(PathBuf::from)
    }
}

pub fn open_folder(p: &std::path::Path) {
    let _ = std::fs::create_dir_all(p);
    let _ = std::process::Command::new("explorer.exe").arg(p).spawn();
}

/// Opens Explorer with the file selected.
pub fn reveal(p: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
}

/// Moves a file to the recycle bin.
pub fn recycle(p: &std::path::Path) -> bool {
    use windows::Win32::UI::Shell::*;
    let mut from = wide(&p.to_string_lossy());
    from.push(0);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

/// Usable area (without the taskbar) and scale of the monitor containing a point.
pub fn work_area(x: i32, y: i32) -> (RectI, f32) {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::HiDpi::*;
    unsafe {
        let m = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut i = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(m, &mut i);
        let (mut dx, mut dy) = (96, 96);
        let _ = GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let r = i.rcWork;
        (RectI::new(r.left, r.top, r.right, r.bottom), dx as f32 / 96.0)
    }
}
