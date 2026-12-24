//! The background thread: Print Screen hotkeys, tray icon and the selection overlay.

use crate::capture::{Capturer, init_thread};
use crate::geom::RectI;
use crate::image8::Image8;
use crate::overlay::{self, Media, Options, Outcome};
use crate::settings::Magnifier;
use crate::winutil::*;
use anyhow::{Context, Result};
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

/// Sent to the interface.
pub enum Event {
    Shot(Image8, RectI),
    Gif { monitor: String, rect: RectI },
    /// The user wants the text in this picture.
    Text(Image8, RectI),
    /// The user wants a fresh overlay after some seconds.
    Delay { secs: u32, media: Media },
    StopRecording,
    ColorCopied(String),
    History,
    Settings,
    Folder,
    Quit,
    Error(String),
    /// Whether Print Screen is ours, reported whenever the hotkeys were set up.
    Hotkeys(HotkeyState),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyState {
    Off,
    /// Caught by our keyboard hook before Windows or Snipping Tool see it.
    Active,
    /// Only the ordinary hotkey worked. Snipping Tool may still win unless its shortcut is turned off.
    HotkeyOnly,
    Failed,
}

pub enum Cmd {
    Open(Media),
    Repeat,
    Configure(Config),
    Quit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub print_screen: bool,
    pub knee: f32,
    pub last: Option<RectI>,
    pub magnifier: Magnifier,
}

#[derive(Clone)]
pub struct Shell {
    tx: Sender<Cmd>,
    hwnd: Arc<AtomicIsize>,
    /// While set, Print Screen stops the recording instead of opening the overlay.
    pub recording: Arc<AtomicBool>,
}

impl Shell {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
        let h = self.hwnd.load(Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), MSG_CMD, WPARAM(0), LPARAM(0));
            }
        }
    }
}

const MSG_CMD: u32 = WM_APP + 1;
const MSG_TRAY: u32 = WM_APP + 2;
const MSG_ACTION: u32 = WM_APP + 3;
/// Another copy of HDRSnap was started. wParam 2: quit, 1: open settings, 0: open the overlay.
pub const MSG_SECOND: u32 = WM_APP + 4;
pub const WINDOW_CLASS: PCWSTR = w!("HDRSnapShell");

const HK_OPEN: i32 = 1;
const HK_GIF: i32 = 2;
const HK_REPEAT: i32 = 3;

const ACT_TRAY_CLICK: usize = 1;
const ACT_TRAY_MENU: usize = 2;
const ACT_HOOK: usize = 10;

const TRAY_RETRY: usize = 1;

thread_local! {
    static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
    /// Requests that arrived while the tray menu or the overlay ran its own message loop.
    static PENDING: RefCell<Vec<(u32, usize)>> = const { RefCell::new(Vec::new()) };
}
static HOOK_TARGET: AtomicIsize = AtomicIsize::new(0);
static HELD: AtomicBool = AtomicBool::new(false);
/// Time of the last press or repeat while held.
static HELD_AT: AtomicU32 = AtomicU32::new(0);

pub fn spawn(cfg: Config, on: impl Fn(Event) + Send + 'static) -> Shell {
    let (tx, rx) = channel();
    let shell = Shell { tx, hwnd: Default::default(), recording: Default::default() };
    let s = shell.clone();
    std::thread::Builder::new()
        .name("shell".into())
        .spawn(move || {
            init_thread();
            if let Err(e) = main_loop(&s, rx, cfg, &on) {
                on(Event::Error(format!("HDRSnap could not start its background service: {e:#}")));
            }
        })
        .expect("thread");
    shell
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        let act = |a: usize| {
            let _ = PostMessageW(Some(h), MSG_ACTION, WPARAM(a), LPARAM(0));
        };
        if m == MSG_TRAY {
            match l.0 as u32 & 0xffff {
                WM_LBUTTONUP => act(ACT_TRAY_CLICK),
                WM_CONTEXTMENU | WM_RBUTTONUP => act(ACT_TRAY_MENU),
                _ => {}
            }
            return LRESULT(0);
        }
        if matches!(m, MSG_ACTION | MSG_SECOND | WM_HOTKEY) {
            // Normally the main loop takes these. Getting here means a menu or the overlay is open.
            PENDING.with_borrow_mut(|p| p.push((m, w.0)));
            let _ = EndMenu();
            return LRESULT(0);
        }
        if m != 0 && m == TASKBAR_CREATED.get() || m == WM_TIMER && w.0 == TRAY_RETRY {
            show_tray(h);
            return LRESULT(0);
        }
        DefWindowProcW(h, m, w, l)
    }
}

/// Sees Print Screen before anyone else and swallows it. On Windows 11 an ordinary hotkey is not enough:
/// `RegisterHotKey` reports success, yet Snipping Tool still receives the key while its shortcut is enabled.
unsafe extern "system" fn key_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let k = &*(l.0 as *const KBDLLHOOKSTRUCT);
            let overlay = overlay::OPEN.load(Relaxed);
            if overlay != 0 && k.vkCode == VK_ESCAPE.0 as u32 && w.0 as u32 == WM_KEYDOWN {
                let _ = PostMessageW(Some(HWND(overlay as *mut _)), WM_KEYDOWN, WPARAM(VK_ESCAPE.0 as usize), LPARAM(0));
                return LRESULT(1);
            }
            if k.vkCode == VK_SNAPSHOT.0 as u32 {
                let down = |v: VIRTUAL_KEY| GetAsyncKeyState(v.0 as i32) < 0;
                if matches!(w.0 as u32, WM_KEYUP | WM_SYSKEYUP) {
                    // Swallow the release only if we swallowed the press.
                    if HELD.swap(false, Relaxed) {
                        return LRESULT(1);
                    }
                } else if !down(VK_MENU) && !down(VK_LWIN) && !down(VK_RWIN) {
                    // Alt+Print Screen and Win+Print Screen stay with Windows.
                    // A release can get lost on the lock screen, so a press only counts as a repeat shortly after.
                    let repeat = k.time.wrapping_sub(HELD_AT.swap(k.time, Relaxed)) < 1500;
                    if !HELD.swap(true, Relaxed) || !repeat {
                        let id = if down(VK_CONTROL) { HK_GIF } else if down(VK_SHIFT) { HK_REPEAT } else { HK_OPEN };
                        let h = HWND(HOOK_TARGET.load(Relaxed) as *mut _);
                        let _ = PostMessageW(Some(h), MSG_ACTION, WPARAM(ACT_HOOK + id as usize), LPARAM(0));
                    }
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, code, w, l)
    }
}

/// The hook runs on its own thread that does nothing else. Windows drops hooks that answer slowly, and the
/// overlay thread is busy while it captures.
struct Hook {
    thread: u32,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Hook {
    fn start(target: HWND) -> Option<Hook> {
        HOOK_TARGET.store(target.0 as isize, Relaxed);
        HELD.store(false, Relaxed);
        let (tx, rx) = channel();
        let join = std::thread::Builder::new()
            .name("keys".into())
            .spawn(move || unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                let mut msg = MSG::default();
                // Make sure the queue exists before anyone posts WM_QUIT to it.
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let inst = GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).ok();
                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), inst, 0);
                let _ = tx.send(hook.is_ok().then(|| GetCurrentThreadId()));
                if let Ok(h) = hook {
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(h);
                }
            })
            .ok()?;
        let thread = rx.recv().ok()??;
        Some(Hook { thread, join: Some(join) })
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct Keys {
    hwnd: HWND,
    hook: Option<Hook>,
}

impl Keys {
    fn clear(&mut self) {
        self.hook = None;
        for id in [HK_OPEN, HK_GIF, HK_REPEAT] {
            unsafe {
                let _ = UnregisterHotKey(Some(self.hwnd), id);
            }
        }
    }

    fn set(&mut self, on: bool) -> HotkeyState {
        self.clear();
        if !on {
            return HotkeyState::Off;
        }
        self.hook = Hook::start(self.hwnd);
        // Also register normally: hooks do not run while a program with administrator rights is in front.
        // A key swallowed by the hook never reaches these, so nothing fires twice.
        let reg = |id, m: HOT_KEY_MODIFIERS| unsafe {
            RegisterHotKey(Some(self.hwnd), id, m | MOD_NOREPEAT, VK_SNAPSHOT.0 as u32).is_ok()
        };
        let main = reg(HK_OPEN, HOT_KEY_MODIFIERS(0));
        reg(HK_GIF, MOD_CONTROL);
        reg(HK_REPEAT, MOD_SHIFT);
        match (self.hook.is_some(), main) {
            (true, _) => HotkeyState::Active,
            (false, true) => HotkeyState::HotkeyOnly,
            (false, false) => HotkeyState::Failed,
        }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        self.clear();
    }
}

struct Tray {
    data: NOTIFYICONDATAW,
}

impl Tray {
    fn new(hwnd: HWND, inst: HINSTANCE) -> Tray {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: MSG_TRAY,
            ..Default::default()
        };
        unsafe {
            let size = GetSystemMetrics(SM_CXSMICON);
            // Icon 1 is embedded in the program; examples and tests fall back to a stock icon.
            data.hIcon = LoadImageW(Some(inst), PCWSTR(1 as *const u16), IMAGE_ICON, size, size, LR_DEFAULTCOLOR)
                .map(|h| HICON(h.0))
                .or_else(|_| LoadIconW(None, IDI_APPLICATION))
                .unwrap_or_default();
        }
        let tip = wide("HDRSnap - press Print Screen");
        data.szTip[..tip.len()].copy_from_slice(&tip);
        Tray { data }
    }

    fn add(&self) -> bool {
        unsafe { Shell_NotifyIconW(NIM_ADD, &self.data).as_bool() || Shell_NotifyIconW(NIM_MODIFY, &self.data).as_bool() }
    }
}

/// Explorer may still be busy right after signing in, so keep trying until the icon is there.
fn show_tray(hwnd: HWND) {
    let ok = TRAY.with_borrow(|t| t.as_ref().is_none_or(Tray::add));
    unsafe {
        if ok {
            let _ = KillTimer(Some(hwnd), TRAY_RETRY);
        } else {
            SetTimer(Some(hwnd), TRAY_RETRY, 2000, None);
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.data);
        }
    }
}

/// Lets the tray menu follow the dark theme. Undocumented but stable since Windows 10 1903; skipped if absent.
fn allow_dark_menus() {
    unsafe {
        if let Ok(lib) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            && let Some(f) = GetProcAddress(lib, PCSTR(135 as *const u8))
        {
            let set_mode: extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            set_mode(1);
        }
    }
}

const MENU: &[(usize, &str)] = &[
    (1, "Screenshot\tPrint Screen"),
    (2, "Record GIF\tCtrl+Print Screen"),
    (10, "Copy text from the screen"),
    (3, "Repeat last area\tShift+Print Screen"),
    (0, ""),
    (4, "Screenshot in 3 seconds"),
    (5, "Screenshot in 10 seconds"),
    (0, ""),
    (6, "History"),
    (7, "Open pictures folder"),
    (8, "Settings"),
    (0, ""),
    (9, "Quit HDRSnap"),
];

fn tray_menu(hwnd: HWND, has_last: bool) -> usize {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return 0 };
        for &(id, label) in MENU {
            let flags = if id == 0 {
                MF_SEPARATOR
            } else if id == 3 && !has_last {
                MF_STRING | MF_GRAYED
            } else {
                MF_STRING
            };
            let _ = AppendMenuW(menu, flags, id, PCWSTR(wide(label).as_ptr()));
        }
        let _ = SetMenuDefaultItem(menu, 1, 0);
        // Needed so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let (x, y) = cursor_pos();
        let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, x, y, None, hwnd, None);
        let _ = DestroyMenu(menu);
        id.0 as usize
    }
}

fn main_loop(shell: &Shell, rx: Receiver<Cmd>, mut cfg: Config, on: &dyn Fn(Event)) -> Result<()> {
    allow_dark_menus();
    let (hwnd, inst) = unsafe {
        let inst: HINSTANCE = GetModuleHandleW(None)?.into();
        TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst, lpszClassName: WINDOW_CLASS, ..Default::default() };
        RegisterClassW(&wc);
        // A normal hidden window: message-only windows do not hear about Explorer restarts.
        let h = CreateWindowExW(WS_EX_TOOLWINDOW, WINDOW_CLASS, w!("HDRSnap"), WS_POPUP, 0, 0, 0, 0, None, None, Some(inst), None)
            .context("no window")?;
        (h, inst)
    };
    shell.hwnd.store(hwnd.0 as isize, Relaxed);
    TRAY.set(Some(Tray::new(hwnd, inst)));
    show_tray(hwnd);
    // Removes the icon on every way out.
    struct RemoveTray;
    impl Drop for RemoveTray {
        fn drop(&mut self) {
            TRAY.set(None);
        }
    }
    let _tray = RemoveTray;
    let mut keys = Keys { hwnd, hook: None };
    on(Event::Hotkeys(keys.set(cfg.print_screen)));
    let cap = Capturer::new();
    // Creating the graphics device takes a while; do it now so the first press is quick too.
    let _ = cap.monitors().map(|m| m.iter().for_each(|m| drop(m.gpu.d2d().map(|_| ()))));

    let open = |media: Media, cfg: &mut Config| {
        if shell.recording.load(Relaxed) {
            on(Event::StopRecording);
            return;
        }
        let r = overlay::run(&cap, &Options { media, last: cfg.last, knee: cfg.knee, magnifier: cfg.magnifier });
        cap.trim();
        // Pressing the key again while the overlay is open does nothing.
        PENDING.take();
        match r {
            Ok(Outcome::Cancelled) => {}
            Ok(Outcome::Image(img, rect)) => {
                cfg.last = Some(rect);
                on(Event::Shot(img, rect));
            }
            Ok(Outcome::Gif { monitor, rect }) => {
                cfg.last = Some(rect);
                on(Event::Gif { monitor, rect });
            }
            Ok(Outcome::Text(img, rect)) => {
                cfg.last = Some(rect);
                on(Event::Text(img, rect));
            }
            Ok(Outcome::Delay { secs, media }) => on(Event::Delay { secs, media }),
            Ok(Outcome::ColorCopied(c)) => on(Event::ColorCopied(c)),
            Err(e) => on(Event::Error(format!("The screen could not be captured: {e:#}"))),
        }
    };
    let repeat = |cfg: &mut Config| {
        if shell.recording.load(Relaxed) {
            on(Event::StopRecording);
            return;
        }
        let Some(rect) = cfg.last else { return open(Media::Image, cfg) };
        match overlay::capture_rect(&cap, rect, cfg.knee) {
            Ok(img) => on(Event::Shot(img, rect)),
            Err(_) => open(Media::Image, cfg),
        }
        cap.trim();
    };
    let hotkey = |id: i32, cfg: &mut Config| match id {
        HK_OPEN => open(Media::Image, cfg),
        HK_GIF => open(Media::Gif, cfg),
        HK_REPEAT => repeat(cfg),
        _ => {}
    };

    loop {
        let mut msg = MSG::default();
        if !unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
            break;
        }
        if matches!(msg.message, MSG_ACTION | MSG_SECOND | WM_HOTKEY) {
            PENDING.with_borrow_mut(|p| p.push((msg.message, msg.wParam.0)));
        } else {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        while let Some((m, w)) = PENDING.with_borrow_mut(|p| if p.is_empty() { None } else { Some(p.remove(0)) }) {
            match (m, w) {
                (WM_HOTKEY, id) => hotkey(id as i32, &mut cfg),
                (MSG_SECOND, 1) => on(Event::Settings),
                (MSG_SECOND, 2) => on(Event::Quit),
                (MSG_SECOND, _) | (MSG_ACTION, ACT_TRAY_CLICK) => open(Media::Image, &mut cfg),
                (MSG_ACTION, ACT_TRAY_MENU) => match tray_menu(hwnd, cfg.last.is_some()) {
                    1 => open(Media::Image, &mut cfg),
                    2 => open(Media::Gif, &mut cfg),
                    3 => repeat(&mut cfg),
                    4 => on(Event::Delay { secs: 3, media: Media::Image }),
                    5 => on(Event::Delay { secs: 10, media: Media::Image }),
                    6 => on(Event::History),
                    7 => on(Event::Folder),
                    8 => on(Event::Settings),
                    9 => on(Event::Quit),
                    10 => open(Media::Text, &mut cfg),
                    _ => {}
                },
                (MSG_ACTION, n) if n > ACT_HOOK => hotkey((n - ACT_HOOK) as i32, &mut cfg),
                _ => {}
            }
        }
        // Commands may also have been queued while the overlay was open.
        while let Ok(c) = rx.try_recv() {
            match c {
                Cmd::Open(m) => open(m, &mut cfg),
                Cmd::Repeat => repeat(&mut cfg),
                Cmd::Configure(new) => {
                    if new.print_screen != cfg.print_screen {
                        on(Event::Hotkeys(keys.set(new.print_screen)));
                    }
                    cfg = new;
                }
                Cmd::Quit => return Ok(()),
            }
        }
    }
    Ok(())
}

/// Tells an already running copy to come forward. False when there is none.
pub fn wake_other(settings: bool) -> bool {
    unsafe {
        match FindWindowW(WINDOW_CLASS, None) {
            Ok(h) => {
                // This program was started by the user, so it may pass on the right to come to the front.
                let _ = AllowSetForegroundWindow(ASFW_ANY);
                PostMessageW(Some(h), MSG_SECOND, WPARAM(settings as usize), LPARAM(0)).is_ok()
            }
            Err(_) => false,
        }
    }
}

/// Does the same as "Quit HDRSnap" in the tray menu of the running copy, including the question about unsaved
/// work, and waits for it. Returns the exit code of `--quit`: 0 closed, 1 still running, 2 there was none.
pub fn quit_other() -> i32 {
    unsafe {
        // A copy that is still starting has no window yet.
        let start = std::time::Instant::now();
        let h = loop {
            if let Ok(h) = FindWindowW(WINDOW_CLASS, None) {
                break h;
            }
            let Ok(m) = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, INSTANCE) else { return 2 };
            let _ = CloseHandle(m);
            if start.elapsed().as_secs() >= 10 {
                return 1;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else { return 1 };
        let sent = PostMessageW(Some(h), MSG_SECOND, WPARAM(2), LPARAM(0)).is_ok();
        let gone = sent && WaitForSingleObject(process, 10_000) == WAIT_OBJECT_0;
        let _ = CloseHandle(process);
        if gone { 0 } else { 1 }
    }
}

const INSTANCE: PCWSTR = w!("Local\\HDRSnap.SingleInstance");

/// Exactly one HDRSnap per user session. Keep the returned handle alive.
pub fn single_instance() -> Option<HANDLE> {
    unsafe {
        let h = CreateMutexW(None, false, INSTANCE).ok()?;
        (GetLastError() != ERROR_ALREADY_EXISTS).then_some(h)
    }
}

