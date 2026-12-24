//! Checks what HDRSnap puts on the clipboard. Runs in a private window station, which has a clipboard of its
//! own, so the user's clipboard stays untouched.

use hdrsnap::clipboard::*;
use hdrsnap::image8::Image8;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::core::*;

fn check(ok: bool, what: &str) {
    println!("{}  {what}", if ok { "ok   " } else { "FAIL " });
}

fn main() {
    unsafe {
        const ALL: u32 = 0x37f | 0x000f_0000;
        let station = CreateWindowStationW(PCWSTR::null(), 0, ALL, None).expect("no private window station");
        SetProcessWindowStation(station).expect("could not switch");
        let desk = CreateDesktopW(w!("test"), PCWSTR::null(), None, DESKTOP_CONTROL_FLAGS(0), 0x1ff | 0x000f_0000, None).expect("no desktop");
        SetThreadDesktop(desk).expect("could not switch desktop");
        // The user's clipboard belongs to the station "WinSta0". Never go on with that one.
        let mut name = [0u16; 128];
        let own = HANDLE(GetProcessWindowStation().unwrap().0);
        GetUserObjectInformationW(own, UOI_NAME, Some(name.as_mut_ptr() as *mut _), 256, None).unwrap();
        let name = String::from_utf16_lossy(&name[..name.iter().position(|c| *c == 0).unwrap()]);
        assert!(!name.is_empty() && !name.eq_ignore_ascii_case("WinSta0"), "still on {name}, stopping");
        println!("info   using the private station {name}");
        // Windows reuses the station while any program still has it open, so old test data may be left in it.
        OpenClipboard(None).unwrap();
        println!("info   formats left from before: {}", CountClipboardFormats());
        let _ = CloseClipboard();

        let (w, h) = (7u32, 5u32); // Odd sizes catch wrong row padding.
        let img = Image8::from_px(w, h, (0..w * h).flat_map(|i| [(i * 7) as u8, 255 - i as u8, (i * 3) as u8, 255]).collect());
        copy_image(&img, &img.encode_png().unwrap()).unwrap();
        OpenClipboard(None).unwrap();
        let png = RegisterClipboardFormatW(w!("PNG"));
        let g = HGLOBAL(GetClipboardData(png).unwrap().0);
        let bytes = std::slice::from_raw_parts(GlobalLock(g) as *const u8, GlobalSize(g)).to_vec();
        let _ = GlobalUnlock(g);
        let p = std::env::temp_dir().join(format!("hdrsnap_clip_{}.png", std::process::id()));
        std::fs::write(&p, &bytes).unwrap();
        check(Image8::load_png(&p).is_ok_and(|i| i.px == img.px), "PNG format holds the same pixels");

        // Programs asking for a plain bitmap get one that Windows makes from the DIB.
        let bmp = HBITMAP(GetClipboardData(2).unwrap().0);
        let dc = CreateCompatibleDC(None);
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        GetDIBits(dc, bmp, 0, h, Some(px.as_mut_ptr() as *mut _), &mut bi, DIB_RGB_COLORS);
        let same = px.chunks(4).zip(img.px.chunks(4)).all(|(a, b)| a[0] == b[2] && a[1] == b[1] && a[2] == b[0]);
        check(same, "bitmap format holds the same pixels, right way up");
        let _ = CloseClipboard();

        copy_file(&p).unwrap();
        OpenClipboard(None).unwrap();
        let d = HDROP(GetClipboardData(15).unwrap().0);
        let mut name = [0u16; 400];
        let n = DragQueryFileW(d, 0, Some(&mut name)) as usize;
        check(DragQueryFileW(d, u32::MAX, None) == 1 && String::from_utf16_lossy(&name[..n]) == p.to_string_lossy(), "file format names the file");
        let _ = CloseClipboard();

        let text = "#ff8800 ü\tsecond column\r\nsecond line";
        copy_text(text).unwrap();
        OpenClipboard(None).unwrap();
        let g = HGLOBAL(GetClipboardData(13).unwrap().0);
        let t = PCWSTR(GlobalLock(g) as *const u16).to_string().unwrap();
        let _ = GlobalUnlock(g);
        let _ = CloseClipboard();
        check(t == text, "text, with its columns and lines");
        let _ = std::fs::remove_file(&p);
    }
}
