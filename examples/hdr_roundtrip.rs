//! Shows known SDR and HDR colours in two small windows, captures the screen through the real capture path
//! and compares. Only its own two windows are read back. Needs an HDR display for the highlight part.

use anyhow::Result;
use hdrsnap::{capture::*, geom::RectI, tonemap::*};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

fn pump(ms: u64) {
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(ms) {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            unsafe { DispatchMessageW(&msg) };
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn main() -> Result<()> {
    init_process();
    init_thread();
    let cap = Capturer::new();
    let mons = cap.monitors()?;
    let m = &mons[0];
    println!("monitor {:?} hdr={} white={} ({} nits) peak={} nits", m.rect, m.hdr, m.white, m.white * 80.0, m.max_nits);
    unsafe {
        let inst: HINSTANCE = GetModuleHandleW(None)?.into();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("rt"), ..Default::default() };
        RegisterClassW(&wc);
        let (x, y) = (m.rect.l + 200, m.rect.t + 200);
        let mk = |x, y, w, h| {
            CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("rt"), w!("roundtrip"), WS_POPUP, x, y, w, h, None, None, Some(inst), None)
        };
        let sdr = mk(x, y, 512, 96)?;
        let hdr = mk(x, y + 96, 512, 96)?;
        for h in [sdr, hdr] {
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        }

        // HDR window: eight patches at known brightness.
        let nits = [40.0f32, 80.0, 200.0, 250.0, 300.0, 400.0, 600.0, 800.0];
        let fac: IDXGIFactory2 = CreateDXGIFactory1()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: 512, Height: 96, Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD, ..Default::default()
        };
        let sc: IDXGISwapChain3 = fac.CreateSwapChainForHwnd(&m.gpu.device, hdr, &desc, None, None)?.cast()?;
        sc.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)?;
        let bb: ID3D11Texture2D = sc.GetBuffer(0)?;
        let half = |v: f32| -> u16 { (0..0x7c00u16).min_by(|&a, &b| (half_to_f32(a) - v).abs().total_cmp(&(half_to_f32(b) - v).abs())).unwrap() };
        let cols: Vec<[u16; 4]> = nits.iter().map(|n| { let v = half(n / 80.0); [v, v, v, half(1.0)] }).collect();
        let buf: Vec<u16> = (0..96).flat_map(|_| (0..512).flat_map(|x| cols[x / 64])).collect();
        m.gpu.ctx.UpdateSubresource(&bb, 0, None, buf.as_ptr() as *const _, 512 * 8, 0);
        sc.Present(1, DXGI_PRESENT(0)).ok()?;
        pump(100);

        // SDR window: every grey level, plus red and blue ramps, drawn like an ordinary app.
        let expect = |x: usize, y: usize| { let v = (x / 2) as u8; if y < 32 { [v, v, v] } else if y < 64 { [v, 0, 255 - v] } else { [30, v, 90] } };
        let bgra: Vec<u8> = (0..96).flat_map(|y| (0..512).flat_map(move |x| { let c = expect(x, y); [c[2], c[1], c[0], 255] })).collect();
        let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: 512, biHeight: -96, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
        let dc = GetDC(Some(sdr));
        SetDIBitsToDevice(dc, 0, 0, 512, 96, 0, 0, 0, 96, bgra.as_ptr() as *const _, &bi, DIB_RGB_COLORS);
        ReleaseDC(Some(sdr), dc);
        pump(250);

        for pass in ["Desktop Duplication", "Graphics Capture"] {
            let t = Instant::now();
            let f = if pass == "Desktop Duplication" {
                cap.capture(m)?
            } else {
                // The window itself, which only Graphics Capture can do.
                cap.capture_window(sdr, m)?
            };
            let ms = t.elapsed().as_secs_f32() * 1000.0;
            let (ox, oy) = if f.w == m.rect.w() as u32 { (200, 200) } else { (0, 0) };
            let tm = ToneMapper::new(f.white, f.max_nits, 0.75);
            let raw = f.read(RectI::new(ox, oy, ox + 512, oy + 96))?;
            let out = tm.convert(&raw);
            let (mut bad, mut worst) = (0, 0);
            for y in 0..96 {
                for x in 0..512 {
                    let (a, b) = (out.pixel(x, y), expect(x as usize, y as usize));
                    let d = (0..3).map(|c| (a[c] as i32 - b[c] as i32).abs()).max().unwrap();
                    worst = worst.max(d);
                    bad += (d > 0) as u32;
                }
            }
            println!("{pass}: {ms:.1} ms, format {:?}, SDR pixels differing: {bad} of 49152, worst difference {worst}", f.format);
            if ox > 0 {
                let raw = f.read(RectI::new(ox, oy + 96, ox + 512, oy + 192))?;
                let out = tm.convert(&raw);
                println!("  detected highlight peak: {:.2}x SDR white", tm.peak(&raw));
                for (i, n) in nits.iter().enumerate() {
                    let o = (48 * 512 + i * 64 + 32) * 8;
                    let v = half_to_f32(u16::from_le_bytes([raw.bytes[o], raw.bytes[o + 1]])) * 80.0;
                    println!("  shown {n:>4} nits -> captured {v:>6.1} nits -> sRGB {}", out.pixel(i as u32 * 64 + 32, 48)[0]);
                }
            }
        }
        let _ = DestroyWindow(sdr);
        let _ = DestroyWindow(hdr);
    }
    Ok(())
}
