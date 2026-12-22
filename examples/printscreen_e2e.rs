//! Presses Print Screen for real and checks that HDRSnap's overlay opens and Snipping Tool does not.
//! Waits for a moment without user input first, and closes the overlay again with Esc.

use hdrsnap::settings::Magnifier;
use hdrsnap::shell::{self, Config, Event};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

fn key(vk: VIRTUAL_KEY) {
    let mk = |flags| INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } } };
    unsafe { SendInput(&[mk(KEYBD_EVENT_FLAGS(0)), mk(KEYEVENTF_KEYUP)], size_of::<INPUT>() as i32) };
}

fn idle_ms() -> u32 {
    let mut l = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    unsafe {
        let _ = GetLastInputInfo(&mut l);
        GetTickCount().wrapping_sub(l.dwTime)
    }
}

/// (class, process) of visible windows.
fn windows_now() -> Vec<(String, String)> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        unsafe {
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            if IsWindowVisible(h).as_bool() && cloaked == 0 {
                let mut c = [0u16; 128];
                let n = GetClassNameW(h, &mut c) as usize;
                let mut pid = 0;
                GetWindowThreadProcessId(h, Some(&mut pid));
                let mut exe = String::new();
                if let Ok(p) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                    let mut b = [0u16; 512];
                    let mut len = 512;
                    if QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(b.as_mut_ptr()), &mut len).is_ok() {
                        exe = String::from_utf16_lossy(&b[..len as usize]).rsplit('\\').next().unwrap_or("").to_lowercase();
                    }
                    let _ = CloseHandle(p);
                }
                (*(l.0 as *mut Vec<(String, String)>)).push((String::from_utf16_lossy(&c[..n]), exe));
            }
            true.into()
        }
    }
    let mut v = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

fn main() {
    hdrsnap::capture::init_process();
    // Only take over the key once the computer is quiet, so nobody's own screenshot ends up here.
    let t = Instant::now();
    while idle_ms() < arg(1, 1500) {
        if t.elapsed() > Duration::from_secs(arg(2, 40) as u64) {
            println!("SKIPPED: the computer is in use");
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let l = log.clone();
    let sh = shell::spawn(Config { print_screen: true, knee: 0.75, last: None, magnifier: Magnifier::Always }, move |e| {
        l.lock().unwrap().push(match e {
            Event::Hotkeys(s) => format!("hotkeys {s:?}"),
            Event::Error(e) => format!("error {e}"),
            Event::Shot(i, _) => format!("shot {}x{}", i.w, i.h),
            _ => "other event".into(),
        })
    });
    std::thread::sleep(Duration::from_millis(800));
    let is_snip = |w: &(String, String)| w.1.contains("snippingtool") || w.1.contains("screenclipping");
    let before = windows_now().iter().filter(|w| is_snip(w)).count();
    for round in 1..=3 {
        let t = Instant::now();
        key(VK_SNAPSHOT);
        let mut opened = None;
        while t.elapsed() < Duration::from_secs(2) {
            let mut c = [0u16; 64];
            let n = unsafe { GetClassNameW(GetForegroundWindow(), &mut c) } as usize;
            if String::from_utf16_lossy(&c[..n]) == "HDRSnapOverlay" {
                opened = Some(t.elapsed());
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // Give Snipping Tool time to show up as well, in case Windows sent the key to both.
        std::thread::sleep(Duration::from_millis(if round == 1 { 1500 } else { 200 }));
        let snip = windows_now().iter().filter(|w| is_snip(w)).count();
        println!("press {round}: overlay in front after {opened:?}, Snipping Tool windows before {before} / after {snip}");
        // Close whatever this key press opened, ours or Windows' own.
        if opened.is_some() || snip > before {
            key(VK_ESCAPE);
        }
        if opened.is_none() {
            println!("FAILED, stopping here");
            break;
        }
        std::thread::sleep(Duration::from_millis(400));
        let left = windows_now().iter().filter(|w| w.0 == "HDRSnapOverlay").count();
        println!("         overlay windows left after Esc: {left}");
    }
    println!("log: {:?}", log.lock().unwrap());
    sh.send(shell::Cmd::Quit);
    std::thread::sleep(Duration::from_millis(200));
}

/// Optional arguments: idle time to wait for in ms, longest wait in seconds.
fn arg(n: usize, default: u32) -> u32 {
    std::env::args().nth(n).and_then(|a| a.parse().ok()).unwrap_or(default)
}
