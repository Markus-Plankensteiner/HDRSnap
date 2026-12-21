//! Generated Slint components and helpers for working with their windows.

use crate::image8::Image8;
use slint::{ComponentHandle, Image, Rgba8Pixel, SharedPixelBuffer};
use std::cell::Cell;
use std::time::Duration;
use windows::Win32::Foundation::HWND;

mod generated {
    #![allow(clippy::all)]
    slint::include_modules!();
}
pub use generated::*;

pub const CAPTION: (u8, u8, u8) = (0x1d, 0x1f, 0x24);

thread_local! {
    static HELPER: Cell<bool> = const { Cell::new(false) };
}

/// Must run once before any window exists.
pub fn init_backend() -> Result<(), slint::PlatformError> {
    use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
    slint::BackendSelector::new()
        .backend_name("winit".into())
        .with_winit_window_attributes_hook(|a| {
            if HELPER.get() { a.with_active(false).with_skip_taskbar(true) } else { a }
        })
        .select()
}

/// Windows created inside `f` never take focus when they appear and stay out of the taskbar.
pub fn quietly<R>(f: impl FnOnce() -> R) -> R {
    HELPER.set(true);
    let r = f();
    HELPER.set(false);
    r
}

/// Creates a floating helper window.
pub fn helper<T: ComponentHandle>(make: impl FnOnce() -> Result<T, slint::PlatformError>) -> Result<T, slint::PlatformError> {
    quietly(|| {
        let w = make()?;
        w.window(); // The window attributes are fixed here.
        Ok(w)
    })
}

/// What a window currently shows, for automated checks.
pub fn snapshot(w: &slint::Window) -> anyhow::Result<Image8> {
    let b = w.take_snapshot()?;
    Ok(Image8::from_px(b.width(), b.height(), b.as_bytes().to_vec()))
}

pub fn to_slint(img: &Image8) -> Image {
    let mut b = SharedPixelBuffer::<Rgba8Pixel>::new(img.w, img.h);
    b.make_mut_bytes().copy_from_slice(&img.px);
    Image::from_rgba8_premultiplied(b)
}

pub fn hwnd(w: &slint::Window) -> Option<HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match w.window_handle().window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// Runs `f` as soon as the native window exists, which may be a moment after `show`.
pub fn with_hwnd<T: ComponentHandle + 'static>(w: &T, f: impl Fn(HWND) + 'static) {
    fn attempt<T: ComponentHandle + 'static>(weak: slint::Weak<T>, f: impl Fn(HWND) + 'static, left: u32) {
        let Some(w) = weak.upgrade() else { return };
        match hwnd(w.window()) {
            Some(h) => f(h),
            None if left > 0 => {
                slint::Timer::single_shot(Duration::from_millis(5), move || attempt(weak, f, left - 1));
            }
            None => {}
        }
    }
    attempt(w.as_weak(), f, 100);
}

/// Brings a normal window to the front even if another program is active.
pub fn bring_to_front(h: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::*;
    unsafe {
        if IsIconic(h).as_bool() {
            let _ = ShowWindow(h, SW_RESTORE);
        }
        let _ = SetForegroundWindow(h);
    }
}
