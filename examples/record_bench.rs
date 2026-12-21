//! Records the whole main screen for a few seconds and reports speed and size. Nothing is kept on disk.
//! A small moving square in the top left corner makes sure the picture changes all the time.

use hdrsnap::annotate::Content;
use hdrsnap::capture::Capturer;
use hdrsnap::recorder::{Config, start};
use std::sync::atomic::{AtomicI32, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

static X: AtomicI32 = AtomicI32::new(0);

fn main() {
    hdrsnap::capture::init_process();
    let secs: u64 = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(4);
    std::thread::spawn(|| unsafe {
        unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe {
                if m == WM_TIMER {
                    let dc = GetDC(Some(h));
                    let b = CreateSolidBrush(COLORREF((X.fetch_add(5, Relaxed) as u32 % 200) * 0x010203));
                    FillRect(dc, &RECT { left: 0, top: 0, right: 80, bottom: 80 }, b);
                    let _ = DeleteObject(b.into());
                    ReleaseDC(Some(h), dc);
                }
                DefWindowProcW(h, m, w, l)
            }
        }
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), lpszClassName: w!("HDRSnapBench"), ..Default::default() };
        RegisterClassW(&wc);
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let h = CreateWindowExW(ex, w!("HDRSnapBench"), w!("bench"), WS_POPUP, 0, 0, 80, 80, None, None, None, None).unwrap();
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        SetTimer(Some(h), 1, 15, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
    });
    let m = Capturer::new().monitors().unwrap().remove(0);
    let (tx, rx) = std::sync::mpsc::channel();
    for fps in [20, 33] {
        let tx = tx.clone();
        let c = start(Config { monitor: m.name.clone(), rect: m.rect, fps, max_secs: 60, cursor: true, knee: 0.75 }, move |r| tx.send(r).unwrap());
        std::thread::sleep(Duration::from_secs(secs));
        c.stop();
        let f = rx.recv().unwrap().unwrap().unwrap();
        println!("{fps} fps, {}x{}: {} frames in {} ms = {:.1} fps, {} MB in memory", f.w, f.h, f.len(), f.duration_ms(), f.len() as f64 * 1000.0 / f.duration_ms() as f64, f.stored_bytes() >> 20);
        for scale in [1.0, 0.5] {
            let p = std::env::temp_dir().join(format!("hdrsnap_bench_{}.gif", std::process::id()));
            let t = Instant::now();
            hdrsnap::export::gif(&f, (fps as u64) << 40, &Content::default(), 1.0, scale, &p, |_| true).unwrap();
            println!("   GIF at {:.0} %: {:.1} s, {} MB", scale * 100.0, t.elapsed().as_secs_f32(), std::fs::metadata(&p).unwrap().len() >> 20);
            let _ = std::fs::remove_file(&p);
        }
    }
}
