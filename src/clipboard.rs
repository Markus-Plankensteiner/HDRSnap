//! Puts pictures, GIF files and text on the Windows clipboard.

use crate::image8::Image8;
use crate::winutil::wide;
use anyhow::{Context, Result, anyhow};
use std::path::Path;
use std::time::Duration;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Ole::*;
use windows::Win32::UI::Shell::DROPFILES;
use windows::core::*;

struct Open;

impl Open {
    /// Another program may hold the clipboard for a moment, so try a few times.
    fn new() -> Result<Open> {
        for _ in 0..20 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                let open = Open;
                unsafe { EmptyClipboard()? };
                return Ok(open);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Err(anyhow!("another program is blocking the clipboard"))
    }

    fn put(&self, format: u32, data: &[u8]) -> Result<()> {
        unsafe {
            let h = GlobalAlloc(GMEM_MOVEABLE, data.len())?;
            let p = GlobalLock(h) as *mut u8;
            if p.is_null() {
                let _ = GlobalFree(Some(h));
                return Err(anyhow!("out of memory"));
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            let _ = GlobalUnlock(h);
            if let Err(e) = SetClipboardData(format, Some(HANDLE(h.0))) {
                let _ = GlobalFree(Some(h));
                return Err(e.into());
            }
        }
        Ok(())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn register(name: PCWSTR) -> u32 {
    unsafe { RegisterClipboardFormatW(name) }
}

/// Uncompressed bitmap every Windows program understands. Transparent corners become white.
fn dib(img: &Image8) -> Vec<u8> {
    let head = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: img.w as i32,
        biHeight: img.h as i32,
        biPlanes: 1,
        biBitCount: 32,
        biSizeImage: img.w * img.h * 4,
        ..Default::default()
    };
    let mut out = Vec::with_capacity(40 + img.px.len());
    out.extend_from_slice(unsafe { std::slice::from_raw_parts(&head as *const _ as *const u8, 40) });
    for row in img.px.chunks_exact(img.w as usize * 4).rev() {
        for p in row.chunks_exact(4) {
            let pad = 255 - p[3];
            out.extend_from_slice(&[p[2].saturating_add(pad), p[1].saturating_add(pad), p[0].saturating_add(pad), 255]);
        }
    }
    out
}

/// `png` is the encoded form of the same picture.
pub fn copy_image(img: &Image8, png: &[u8]) -> Result<()> {
    let bitmap = dib(img);
    let c = Open::new()?;
    c.put(register(w!("PNG")), png)?;
    c.put(CF_DIB.0 as u32, &bitmap)
}

/// Copies a file the way Explorer does. Chat programs paste GIFs animated this way.
pub fn copy_file(path: &Path) -> Result<()> {
    let head = DROPFILES { pFiles: size_of::<DROPFILES>() as u32, fWide: true.into(), ..Default::default() };
    let mut data = unsafe { std::slice::from_raw_parts(&head as *const _ as *const u8, size_of::<DROPFILES>()) }.to_vec();
    let text = path.to_str().context("unusual characters in the file name")?;
    data.extend(wide(text).into_iter().chain([0]).flat_map(|c| c.to_le_bytes()));
    let c = Open::new()?;
    c.put(CF_HDROP.0 as u32, &data)?;
    c.put(register(w!("Preferred DropEffect")), &1u32.to_le_bytes())
}

pub fn copy_text(s: &str) -> Result<()> {
    let data: Vec<u8> = wide(s).into_iter().flat_map(|c| c.to_le_bytes()).collect();
    Open::new()?.put(CF_UNICODETEXT.0 as u32, &data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_is_bottom_up_bgr_on_white() {
        let img = Image8::from_px(1, 2, vec![1, 2, 3, 255, 0, 0, 0, 0]);
        let d = dib(&img);
        assert_eq!(d.len(), 48);
        assert_eq!(&d[40..44], &[255, 255, 255, 255]);
        assert_eq!(&d[44..48], &[3, 2, 1, 255]);
    }
}
