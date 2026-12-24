//! Drives the finished program with real key presses and mouse input: screenshot, repeat, pin, GIF, editor, quit.
//! Everything is captured from a test pattern this program shows itself. It waits until the computer is
//! idle and stops at once when somebody uses the mouse or keyboard.
//! Usage: app_e2e <hdrsnap.exe> <work folder> [idle ms] [longest wait in s]

use hdrsnap::image8::Image8;
use hdrsnap::geom::RectI;
use hdrsnap::settings::{Magnifier, Settings};
use hdrsnap::winutil::{cursor_pos, wide};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

static USED: AtomicBool = AtomicBool::new(false);
static X: AtomicI32 = AtomicI32::new(0);
const BLUE: [u8; 3] = [37, 99, 235];
const YELLOW: [u8; 3] = [250, 204, 21];
/// The pattern window: left, top, width, height. The left half is blue, the right half yellow.
const PAT: (i32, i32, i32, i32) = (200, 200, 800, 440);

fn send(i: INPUT) {
    unsafe { SendInput(&[i], size_of::<INPUT>() as i32) };
}
fn key(vk: VIRTUAL_KEY, up: bool) {
    let f = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
    send(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: f, ..Default::default() } } });
}
fn press(modifier: Option<VIRTUAL_KEY>, vk: VIRTUAL_KEY) {
    if let Some(m) = modifier {
        key(m, false);
    }
    key(vk, false);
    key(vk, true);
    if let Some(m) = modifier {
        key(m, true);
    }
}
fn mouse(flags: MOUSE_EVENT_FLAGS, x: i32, y: i32) {
    send(INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: x, dy: y, dwFlags: flags, ..Default::default() } } });
}
fn move_to(x: i32, y: i32) {
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, (x * 65536 + w / 2) / w + 1, (y * 65536 + h / 2) / h + 1);
}
fn click(x: i32, y: i32, down: MOUSE_EVENT_FLAGS, up: MOUSE_EVENT_FLAGS) {
    move_to(x, y);
    pause(120);
    mouse(down, 0, 0);
    pause(40);
    mouse(up, 0, 0);
}
fn drag(a: (i32, i32), b: (i32, i32)) {
    move_to(a.0, a.1);
    pause(80);
    mouse(MOUSEEVENTF_LEFTDOWN, 0, 0);
    for i in 1..=10 {
        move_to(a.0 + (b.0 - a.0) * i / 10, a.1 + (b.1 - a.1) * i / 10);
        pause(12);
    }
    mouse(MOUSEEVENTF_LEFTUP, 0, 0);
}

/// Sleeps, but gives up the whole test as soon as somebody uses the computer.
fn pause(ms: u64) {
    let t = Instant::now();
    loop {
        if USED.load(Relaxed) {
            std::panic::panic_any("in use");
        }
        if t.elapsed() >= Duration::from_millis(ms) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn wait<T>(secs: u64, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(secs) {
        if let Some(v) = f() {
            return Some(v);
        }
        pause(10);
    }
    None
}

unsafe extern "system" fn watch_mouse(c: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if c >= 0 && (*(l.0 as *const MSLLHOOKSTRUCT)).flags & 1 == 0 {
            USED.store(true, Relaxed);
        }
        CallNextHookEx(None, c, w, l)
    }
}
unsafe extern "system" fn watch_keys(c: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if c >= 0 && (*(l.0 as *const KBDLLHOOKSTRUCT)).flags.0 & 0x10 == 0 {
            USED.store(true, Relaxed);
        }
        CallNextHookEx(None, c, w, l)
    }
}

/// The pattern on its own thread, with a black square that moves all the time.
fn pattern() {
    unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        unsafe {
            match m {
                WM_TIMER => {
                    X.fetch_add(8, Relaxed);
                    let _ = InvalidateRect(Some(h), None, false);
                    LRESULT(0)
                }
                WM_PAINT => {
                    let mut p = PAINTSTRUCT::default();
                    let dc = BeginPaint(h, &mut p);
                    let mem = CreateCompatibleDC(Some(dc));
                    let bmp = CreateCompatibleBitmap(dc, PAT.2, PAT.3);
                    let old = SelectObject(mem, bmp.into());
                    let fill = |r: RECT, c: [u8; 3]| {
                        let b = CreateSolidBrush(COLORREF(c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16));
                        FillRect(mem, &r, b);
                        let _ = DeleteObject(b.into());
                    };
                    fill(RECT { left: 0, top: 0, right: PAT.2 / 2, bottom: PAT.3 }, BLUE);
                    fill(RECT { left: PAT.2 / 2, top: 0, right: PAT.2, bottom: PAT.3 }, YELLOW);
                    let x = X.load(Relaxed) % 500 + 100;
                    fill(RECT { left: x, top: 200, right: x + 40, bottom: 240 }, [0, 0, 0]);
                    let _ = BitBlt(dc, 0, 0, PAT.2, PAT.3, Some(mem), 0, 0, SRCCOPY);
                    SelectObject(mem, old);
                    let _ = DeleteObject(bmp.into());
                    let _ = DeleteDC(mem);
                    let _ = EndPaint(h, &p);
                    LRESULT(0)
                }
                _ => DefWindowProcW(h, m, w, l),
            }
        }
    }
    unsafe {
        let inst = HINSTANCE(GetModuleHandleW(None).unwrap().0);
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("HDRSnapPattern"), ..Default::default() };
        RegisterClassW(&wc);
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let h = CreateWindowExW(ex, w!("HDRSnapPattern"), w!("pattern"), WS_POPUP, PAT.0, PAT.1, PAT.2, PAT.3, None, None, Some(inst), None).unwrap();
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        SetTimer(Some(h), 1, 33, None);
        let _m = SetWindowsHookExW(WH_MOUSE_LL, Some(watch_mouse), Some(inst), 0);
        let _k = SetWindowsHookExW(WH_KEYBOARD_LL, Some(watch_keys), Some(inst), 0);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
    }
}

fn idle_ms() -> u32 {
    let mut l = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        let _ = GetLastInputInfo(&mut l);
        GetTickCount().wrapping_sub(l.dwTime)
    }
}
fn window(title: &str) -> Option<HWND> {
    let t = wide(title);
    unsafe { FindWindowW(None, PCWSTR(t.as_ptr())).ok().filter(|h| IsWindowVisible(*h).as_bool()) }
}
fn class_window(class: PCWSTR) -> Option<HWND> {
    unsafe { FindWindowW(class, None).ok() }
}
fn rect(h: HWND) -> RECT {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(h, &mut r);
    }
    r
}
fn files(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> =
        std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == ext)).collect();
    v.sort();
    v
}
fn check(ok: bool, what: &str) {
    println!("{}  {what}", if ok { "ok   " } else { "FAIL " });
}
fn colors(img: &Image8) -> bool {
    let is = |x: u32, y: u32, c: [u8; 3]| img.pixel(x, y) == [c[0], c[1], c[2], 255];
    let (w, h) = (img.w - 1, img.h - 1);
    is(0, 0, BLUE) && is(0, h, BLUE) && is(w, 0, YELLOW) && is(w, h, YELLOW) && is(w / 2, 5, BLUE).max(is(w / 2, 5, YELLOW))
}
fn overlay_open() -> Option<()> {
    unsafe { class_window(w!("HDRSnapOverlay")).filter(|h| GetForegroundWindow() == *h).map(|_| ()) }
}

fn test(out: &Path, pid: u32) {
    let (a, b) = ((PAT.0 + 60, PAT.1 + 40), (PAT.0 + 740, PAT.1 + 400));
    let near = |w: u32, h: u32| w.abs_diff(680) <= 1 && h.abs_diff(360) <= 1;
    check(wait(5, || class_window(w!("HDRSnapShell"))).is_some(), "program started");
    pause(700);
    let front = unsafe { GetForegroundWindow() };

    press(None, VK_SNAPSHOT);
    let t = Instant::now();
    check(wait(2, overlay_open).is_some(), &format!("Print Screen opens the overlay ({} ms)", t.elapsed().as_millis()));
    pause(150);
    drag(a, b);
    let t = Instant::now();
    let shot = wait(5, || files(out, "png").first().cloned());
    let ms = t.elapsed().as_millis();
    pause(150);
    let img = shot.and_then(|p| Image8::load_png(&p).ok());
    check(img.as_ref().is_some_and(|i| near(i.w, i.h)), &format!("screenshot saved {ms} ms after releasing the mouse, {:?}", img.as_ref().map(|i| (i.w, i.h))));
    check(img.as_ref().is_some_and(colors), "colors are exact");
    let preview = wait(3, || window("HDRSnap preview"));
    check(preview.is_some(), "preview is visible");
    check(unsafe { GetForegroundWindow() } == front, "the program used before has the focus again");

    press(Some(VK_SHIFT), VK_SNAPSHOT);
    let second = wait(4, || files(out, "png").get(1).cloned());
    pause(200);
    let again = second.and_then(|p| Image8::load_png(&p).ok());
    check(again.as_ref().zip(img.as_ref()).is_some_and(|(x, y)| (x.w, x.h) == (y.w, y.h) && colors(x)), "Shift+Print Screen repeats the area");

    if let Some(p) = wait(3, || window("HDRSnap preview")) {
        pause(500);
        let r = rect(p);
        click(r.left + (r.right - r.left) * 193 / 300, r.bottom - 25, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP);
        let pin = wait(3, || window("HDRSnap pin"));
        pause(300);
        let r = pin.map(rect).unwrap_or_default();
        check(pin.is_some() && r.left.abs_diff(a.0) <= 1 && r.top.abs_diff(a.1) <= 1 && near((r.right - r.left) as u32, (r.bottom - r.top) as u32), &format!("pin sits exactly on the captured area ({}, {}, {}x{})", r.left, r.top, r.right - r.left, r.bottom - r.top));
        if pin.is_some() {
            click(a.0 + 100, a.1 + 200, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP);
            check(wait(2, || window("HDRSnap pin").is_none().then_some(())).is_some(), "right click closes the pin");
        }
    }

    press(None, VK_SNAPSHOT);
    let opened = wait(2, overlay_open).is_some();
    pause(150);
    press(None, VK_ESCAPE);
    let gone = wait(2, || class_window(w!("HDRSnapOverlay")).is_none().then_some(())).is_some();
    check(opened && gone, "Esc closes the overlay");

    // Only the plain part of the pattern: without any text, the user's clipboard stays as it is.
    let shots = files(out, "png").len();
    press(None, VK_SNAPSHOT);
    let opened = wait(2, overlay_open).is_some();
    pause(150);
    press(None, VK_T);
    pause(50);
    drag(a, (b.0, PAT.1 + 180));
    let note = wait(5, || window("HDRSnap text"));
    check(opened && note.is_some(), "T reads text instead, and a message says when there is none");
    check(files(out, "png").len() == shots, "reading text saves no picture");
    if let Some(p) = note {
        pause(500);
        let r = rect(p);
        click((r.left + r.right) / 2, r.bottom - 25, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP);
        check(wait(2, || window("HDRSnap text").is_none().then_some(())).is_some(), "Close closes the message");
    }

    // The settings of this test show the zoomed view only while Ctrl is held.
    let cap = hdrsnap::capture::Capturer::new();
    move_to(PAT.0 + 30, PAT.1 + 30);
    pause(100);
    press(None, VK_SNAPSHOT);
    let opened = wait(2, overlay_open).is_some();
    let look = || {
        pause(250);
        // Right below the pointer, where the zoomed view appears. The screen is frozen, so nothing else changes.
        hdrsnap::overlay::capture_rect(&cap, RectI::new(PAT.0 + 50, PAT.1 + 50, PAT.0 + 390, PAT.1 + 430), 0.75).ok()
    };
    let before = look();
    key(VK_CONTROL, false);
    let held = look();
    key(VK_CONTROL, true);
    let after = look();
    let changed = |a: &Option<Image8>, b: &Option<Image8>| {
        a.as_ref().zip(b.as_ref()).map(|(a, b)| a.px.chunks(4).zip(b.px.chunks(4)).filter(|(a, b)| a != b).count())
    };
    let (on, off) = (changed(&before, &held), changed(&before, &after));
    check(opened && on.is_some_and(|n| n > 2000) && off == Some(0), &format!("holding Ctrl shows the zoomed view, releasing hides it ({on:?} and {off:?} pixels differ)"));
    press(None, VK_ESCAPE);
    wait(2, || class_window(w!("HDRSnapOverlay")).is_none().then_some(()));
    pause(200);

    // Starting the program again has to reach the copy that is running, without any key press before it.
    let _ = std::process::Command::new(std::env::args().nth(1).unwrap()).arg("--capture").status();
    check(wait(2, overlay_open).is_some(), "starting it again with --capture opens the overlay, with keyboard focus");
    pause(150);
    press(None, VK_ESCAPE);
    check(wait(2, || class_window(w!("HDRSnapOverlay")).is_none().then_some(())).is_some(), "and Esc closes it again");
    pause(200);

    press(Some(VK_CONTROL), VK_SNAPSHOT);
    check(wait(2, overlay_open).is_some(), "Ctrl+Print Screen opens the overlay");
    pause(150);
    drag(a, b);
    // Recordings include the pointer, and its tip would cover the corner that is checked below.
    move_to(b.0 + 30, b.1 + 30);
    check(wait(2, || window("HDRSnap recording")).is_some(), "recording controls are visible");
    pause(1000 + 2600);
    press(None, VK_SNAPSHOT);
    let gif = wait(12, || files(out, "gif").first().cloned());
    pause(100);
    match gif.map(|p| (std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0), hdrsnap::gifio::load(&p))) {
        Some((len, Ok(g))) => {
            let ms = g.duration_ms();
            check(near(g.w, g.h), &format!("GIF is {}x{}, {} KB", g.w, g.h, len / 1024));
            check((2000..3200).contains(&ms), &format!("GIF lasts {ms} ms (recorded about 2600)"));
            check(g.len() >= ms as usize / 1000 * 15, &format!("GIF has {} frames", g.len()));
            let close = |p: [u8; 4], c: [u8; 3]| (0..3).all(|i| p[i].abs_diff(c[i]) <= 4);
            let good = (0..g.len()).all(|i| {
                let f = g.get(i);
                close(f.pixel(0, 0), BLUE) && close(f.pixel(f.w - 1, f.h - 1), YELLOW) && close(f.pixel(f.w - 1, 0), YELLOW)
            });
            check(good, "colors in all GIF frames are right, no recording frame visible");
        }
        Some((_, Err(e))) => check(false, &format!("GIF is not readable: {e:#}")),
        None => check(false, "GIF was saved"),
    }
    check(window("HDRSnap recording").is_none(), "recording controls are gone");

    if let Some(p) = wait(3, || window("HDRSnap preview")) {
        pause(700);
        let r = rect(p);
        click((r.left + r.right) / 2, r.top + 80, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP);
        let ed = wait(4, || window("HDRSnap editor"));
        pause(500);
        check(ed.is_some(), "clicking the preview opens the editor");
        check(ed.is_some_and(|h| unsafe { GetForegroundWindow() } == h), "the editor is in front");
        if let Some(h) = ed {
            unsafe {
                let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            check(wait(2, || window("HDRSnap editor").is_none().then_some(())).is_some(), "the editor closes");
        }
    } else {
        check(false, "preview after recording");
    }
    pause(500);
    let o = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]).output().unwrap();
    println!("info   process afterwards: {}", String::from_utf8_lossy(&o.stdout).trim());
}

fn wait_exit(app: &mut std::process::Child) -> Option<i32> {
    for _ in 0..30 {
        if let Ok(Some(s)) = app.try_wait() {
            return s.code();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn main() {
    hdrsnap::capture::init_process();
    hdrsnap::capture::init_thread();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let work = PathBuf::from(&args[1]);
    let num = |i: usize, d: u32| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(d);
    let (data, out) = (work.join("data"), work.join("out"));
    for d in [&data, &out] {
        std::fs::create_dir_all(d).unwrap();
        for f in std::fs::read_dir(d).unwrap().flatten() {
            std::fs::remove_file(f.path()).unwrap();
        }
    }
    // The clipboard belongs to the user, so copying is off here and tested separately.
    let s = Settings { folder: out.clone(), auto_copy: false, gif_countdown: 1, magnifier: Magnifier::WithCtrl, first_run_done: true, ..Default::default() };
    std::fs::write(data.join("settings.json"), serde_json::to_vec(&s).unwrap()).unwrap();
    let t = Instant::now();
    while idle_ms() < num(2, 8000) {
        if t.elapsed() > Duration::from_secs(num(3, 40) as u64) {
            println!("SKIPPED: the computer is in use");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Never drive a copy that belongs to the user.
    if class_window(w!("HDRSnapShell")).is_some() {
        println!("SKIPPED: HDRSnap is already running");
        return;
    }
    std::thread::spawn(pattern);
    std::thread::sleep(Duration::from_millis(200));
    let home = cursor_pos();
    let mut app = std::process::Command::new(&args[0]).arg("--background").env("HDRSNAP_DATA", &data).spawn().unwrap();
    let pid = app.id();
    std::panic::set_hook(Box::new(|_| {}));
    let r = std::panic::catch_unwind(|| test(&out, pid));
    mouse(MOUSEEVENTF_LEFTUP, 0, 0);
    match r {
        Ok(()) => move_to(home.0, home.1),
        Err(_) if USED.load(Relaxed) => {
            key(VK_ESCAPE, false);
            key(VK_ESCAPE, true);
            println!("STOPPED: somebody started using the computer");
        }
        Err(_) => println!("FAIL   the test itself crashed"),
    }
    // By now the editor has used the graphics card, which once made the program crash while closing.
    let quit = std::process::Command::new(&args[0]).arg("--quit").status().ok().and_then(|s| s.code());
    let code = wait_exit(&mut app);
    check(quit == Some(0) && code == Some(0), &format!("--quit closes the program cleanly (answer {quit:?}, exit code {code:?})"));
    let again = std::process::Command::new(&args[0]).arg("--quit").status().ok().and_then(|s| s.code());
    check(again == Some(2), &format!("--quit says when nothing is running (answer {again:?})"));
    let _ = app.kill();
    let _ = app.wait();
}
