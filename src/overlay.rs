//! The frozen-screen overlay for picking an area, window or monitor.
//!
//! One borderless window per monitor shows the captured frame in its original format, so an HDR desktop does
//! not visibly change when the overlay opens. All coordinates are physical pixels on the virtual desktop.

use crate::capture::{Capturer, Frame, Gpu, Monitor};
use crate::geom::RectI;
use crate::image8::Image8;
use crate::settings::Magnifier;
use crate::tonemap::{RawFormat, ToneMapper, srgb_decode};
use crate::winutil::*;
use anyhow::{Context, Result, bail};
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::rc::Rc;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;
use windows_numerics::Vector2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    Image,
    Gif,
    /// The text in the area instead of a picture of it.
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Area,
    Window,
    Screen,
}

pub enum Outcome {
    Cancelled,
    /// A finished screenshot and the desktop area it came from.
    Image(Image8, RectI),
    /// Record this desktop area, which lies on the named monitor.
    Gif { monitor: String, rect: RectI },
    /// Read the text in this picture of a desktop area.
    Text(Image8, RectI),
    /// Close, wait, then start over with a fresh picture.
    Delay { secs: u32, media: Media },
    ColorCopied(String),
}

#[derive(Clone)]
pub struct Options {
    pub media: Media,
    pub last: Option<RectI>,
    pub knee: f32,
    pub magnifier: Magnifier,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Image,
    Gif,
    Text,
    Area,
    Window,
    Screen,
    Repeat,
    Delay(u32),
    Close,
}

const GROUPS: &[&[(Button, &str, &str)]] = &[
    &[(Button::Image, "\u{E722}", "Screenshot"), (Button::Gif, "\u{E714}", "GIF"), (Button::Text, "\u{E8D2}", "Text")],
    &[(Button::Area, "\u{F407}", "Area"), (Button::Window, "\u{E737}", "Window"), (Button::Screen, "\u{E7F4}", "Screen")],
    &[(Button::Repeat, "\u{E72C}", "Last area")],
    &[(Button::Delay(3), "\u{E916}", "3s"), (Button::Delay(5), "\u{E916}", "5s"), (Button::Delay(10), "\u{E916}", "10s")],
    &[(Button::Close, "\u{E711}", "")],
];

pub struct WinInfo {
    pub hwnd: isize,
    pub rect: RectI,
}

/// Everything that decides what the overlay looks like. Kept free of window handles so it can be tested.
pub struct State {
    pub media: Media,
    pub pick: Pick,
    pub cursor: (i32, i32),
    pub drag_from: Option<(i32, i32)>,
    pub hover: Option<Button>,
    pub bar_monitor: usize,
    pub monitors: Vec<RectI>,
    pub windows: Vec<WinInfo>,
    pub last: Option<RectI>,
    /// Show the enlarged pixels next to the pointer.
    pub magnify: bool,
}

pub enum Target {
    Rect(RectI),
    Window(usize),
}

impl State {
    pub fn desktop(&self) -> RectI {
        self.monitors.iter().fold(RectI::default(), |a, m| a.union(m))
    }

    pub fn monitor_at(&self, p: (i32, i32)) -> usize {
        self.monitors.iter().position(|m| m.contains(p.0, p.1)).unwrap_or(0)
    }

    fn window_at(&self, p: (i32, i32)) -> Option<usize> {
        self.windows.iter().position(|w| w.rect.contains(p.0, p.1))
    }

    /// The area being dragged. GIFs stay on the monitor where the drag began.
    pub fn dragged(&self) -> Option<RectI> {
        let from = self.drag_from?;
        if (self.cursor.0 - from.0).abs() < 4 && (self.cursor.1 - from.1).abs() < 4 {
            return None;
        }
        let mut r = RectI::from_points(from, self.cursor);
        // Include the pixel under the pointer.
        r.r += 1;
        r.b += 1;
        let bounds = if self.media == Media::Gif { self.monitors[self.monitor_at(from)] } else { self.desktop() };
        Some(r.intersect(&bounds))
    }

    /// What a click or release right now would capture.
    pub fn target(&self) -> Target {
        if let Some(r) = self.dragged() {
            return Target::Rect(r);
        }
        if self.pick != Pick::Screen
            && let Some(i) = self.window_at(self.cursor)
        {
            return Target::Window(i);
        }
        Target::Rect(self.monitors[self.monitor_at(self.cursor)])
    }

    pub fn target_rect(&self) -> RectI {
        match self.target() {
            Target::Rect(r) => r,
            Target::Window(i) => self.windows[i].rect.intersect(&self.desktop()),
        }
    }

    /// True when another window lies on top of window `i`, or part of it is off screen.
    pub fn is_covered(&self, i: usize) -> bool {
        let r = self.windows[i].rect;
        r.intersect(&self.desktop()) != r || self.windows[..i].iter().any(|w| !w.rect.intersect(&r).is_empty())
    }
}

/// Button rectangles in physical pixels relative to the monitor, plus the bar background.
pub fn bar_layout(mon: RectI, scale: f32) -> (Vec<(Button, &'static str, &'static str, D2D_RECT_F)>, D2D_RECT_F) {
    let s = scale;
    let width = |label: &str| if label.is_empty() { 40.0 } else { 44.0 + label.len() as f32 * 7.2 };
    let total: f32 = GROUPS.iter().map(|g| g.iter().map(|b| width(b.2) + 2.0).sum::<f32>()).sum::<f32>()
        + 13.0 * (GROUPS.len() - 1) as f32
        + 12.0;
    // Shrink on very small or heavily scaled screens so the bar always fits.
    let s = s.min(mon.w() as f32 * 0.96 / total);
    let x0 = ((mon.w() as f32 - total * s) / 2.0).round();
    let y0 = (24.0 * s).round();
    let bar = D2D_RECT_F { left: x0, top: y0, right: x0 + total * s, bottom: y0 + 48.0 * s };
    let mut x = x0 + 6.0 * s;
    let mut out = Vec::new();
    for (gi, g) in GROUPS.iter().enumerate() {
        if gi > 0 {
            x += 13.0 * s;
        }
        for &(b, icon, label) in g.iter() {
            let w = width(label) * s;
            out.push((b, icon, label, D2D_RECT_F { left: x, top: y0 + 6.0 * s, right: x + w, bottom: y0 + 42.0 * s }));
            x += w + 2.0 * s;
        }
    }
    (out, bar)
}

pub fn hit_bar(st: &State, scale: f32) -> Option<Button> {
    let m = st.monitors[st.bar_monitor];
    let (x, y) = ((st.cursor.0 - m.l) as f32, (st.cursor.1 - m.t) as f32);
    let (btns, _) = bar_layout(m, scale);
    btns.iter().find(|b| x >= b.3.left && x < b.3.right && y >= b.3.top && y < b.3.bottom).map(|b| b.0)
}

fn over_bar(st: &State, scale: f32) -> bool {
    let m = st.monitors[st.bar_monitor];
    let (x, y) = ((st.cursor.0 - m.l) as f32, (st.cursor.1 - m.t) as f32);
    let (_, r) = bar_layout(m, scale);
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// Draws the overlay for one monitor.
pub struct Painter {
    ctx: ID2D1DeviceContext,
    dwrite: IDWriteFactory,
    frame: ID2D1Bitmap1,
    linear: bool,
    white: f32,
    scale: f32,
    origin: (i32, i32),
    size: (f32, f32),
}

type Rgb = (u8, u8, u8);
const ACCENT: Rgb = (94, 158, 255);
const REC: Rgb = (255, 92, 92);
const PANEL: Rgb = (28, 29, 33);
const TEXT: Rgb = (238, 240, 245);
const MUTED: Rgb = (160, 164, 176);

impl Painter {
    pub fn new(gpu: &Rc<Gpu>, f: &Frame, dwrite: &IDWriteFactory, origin: (i32, i32), scale: f32) -> Result<Painter> {
        unsafe {
            let ctx = gpu.d2d()?.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            ctx.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let surface: IDXGISurface = f.tex.cast()?;
            let frame = ctx.CreateBitmapFromDxgiSurface(&surface, Some(&bitmap_props(f.format, D2D1_BITMAP_OPTIONS_NONE)))?;
            Ok(Painter {
                ctx,
                dwrite: dwrite.clone(),
                frame,
                linear: f.format == RawFormat::ScRgb16F,
                white: f.white,
                scale,
                origin,
                size: (f.w as f32, f.h as f32),
            })
        }
    }

    /// An interface colour as this monitor's surface expects it.
    fn color(&self, c: Rgb, a: f32) -> D2D1_COLOR_F {
        let f = |v: u8| if self.linear { srgb_decode(v) * self.white } else { v as f32 / 255.0 };
        D2D1_COLOR_F { r: f(c.0), g: f(c.1), b: f(c.2), a }
    }

    fn brush(&self, c: Rgb, a: f32) -> Result<ID2D1SolidColorBrush> {
        Ok(unsafe { self.ctx.CreateSolidColorBrush(&self.color(c, a), None)? })
    }

    fn format(&self, family: PCWSTR, size: f32, weight: DWRITE_FONT_WEIGHT) -> Result<IDWriteTextFormat> {
        unsafe {
            let f = self.dwrite.CreateTextFormat(
                family,
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )?;
            f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            Ok(f)
        }
    }

    fn text(&self, s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, b: &ID2D1SolidColorBrush) {
        let w: Vec<u16> = s.encode_utf16().collect();
        unsafe { self.ctx.DrawText(&w, f, &r, b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    fn panel(&self, r: D2D_RECT_F, radius: f32) -> Result<()> {
        let rr = D2D1_ROUNDED_RECT { rect: r, radiusX: radius, radiusY: radius };
        unsafe {
            self.ctx.FillRoundedRectangle(&rr, &self.brush(PANEL, 1.0)?);
            self.ctx.DrawRoundedRectangle(&rr, &self.brush((255, 255, 255), if self.linear { 0.03 } else { 0.12 })?, 1.0, None);
        }
        Ok(())
    }

    /// `swatch` is the sRGB colour under the pointer, if known.
    pub fn draw(&self, target: &ID2D1Bitmap1, st: &State, index: usize, swatch: Option<[u8; 4]>) -> Result<()> {
        let s = self.scale;
        let (w, h) = self.size;
        let local = |r: RectI| D2D_RECT_F {
            left: (r.l - self.origin.0) as f32,
            top: (r.t - self.origin.1) as f32,
            right: (r.r - self.origin.0) as f32,
            bottom: (r.b - self.origin.1) as f32,
        };
        let here = st.monitor_at(st.cursor) == index;
        let on_bar = st.drag_from.is_none() && index == st.bar_monitor && over_bar(st, self.scale);
        let accent = if st.media == Media::Gif { REC } else { ACCENT };
        unsafe {
            let c = &self.ctx;
            c.SetTarget(target);
            c.BeginDraw();
            c.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            let full = D2D_RECT_F { left: 0.0, top: 0.0, right: w, bottom: h };
            c.DrawBitmap(&self.frame, Some(&full), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None, None);

            // Dim everything except the target. Linear light needs a stronger black for the same impression.
            let sel = if on_bar { RectI::default() } else { st.target_rect() };
            let mon = RectI::new(self.origin.0, self.origin.1, self.origin.0 + w as i32, self.origin.1 + h as i32);
            let visible = sel.intersect(&mon);
            let part = if visible.is_empty() { D2D_RECT_F::default() } else { local(visible) };
            let dim = self.brush((0, 0, 0), if self.linear { 0.66 } else { 0.42 })?;
            for r in [
                D2D_RECT_F { left: 0.0, top: 0.0, right: w, bottom: part.top },
                D2D_RECT_F { left: 0.0, top: part.bottom, right: w, bottom: h },
                D2D_RECT_F { left: 0.0, top: part.top, right: part.left, bottom: part.bottom },
                D2D_RECT_F { left: part.right, top: part.top, right: w, bottom: part.bottom },
            ] {
                if r.right > r.left && r.bottom > r.top {
                    c.FillRectangle(&r, &dim);
                }
            }

            if !visible.is_empty() {
                let t = (1.5 * s).max(1.0).round();
                let e = local(sel);
                let o = D2D_RECT_F { left: e.left - t / 2.0, top: e.top - t / 2.0, right: e.right + t / 2.0, bottom: e.bottom + t / 2.0 };
                // Keep the outline visible when the target fills the monitor.
                let o = D2D_RECT_F {
                    left: o.left.max(t / 2.0),
                    top: o.top.max(t / 2.0),
                    right: o.right.min(w - t / 2.0),
                    bottom: o.bottom.min(h - t / 2.0),
                };
                c.DrawRectangle(&o, &self.brush(accent, 1.0)?, t, None);
                if here || st.drag_from.is_some_and(|p| st.monitor_at(p) == index) {
                    self.size_label(sel, local(sel), (w, h))?;
                }
            }

            if here && !on_bar && st.pick == Pick::Area && st.magnify {
                self.magnifier(st, swatch, accent)?;
            }
            if index == st.bar_monitor && st.drag_from.is_none() {
                self.toolbar(st, accent)?;
            }
            c.EndDraw(None, None)?;
            c.SetTarget(None);
        }
        Ok(())
    }

    fn size_label(&self, sel: RectI, r: D2D_RECT_F, (w, h): (f32, f32)) -> Result<()> {
        let s = self.scale;
        let label = format!("{} × {}", sel.w(), sel.h());
        let (lw, lh) = ((label.chars().count() as f32 * 7.4 + 18.0) * s, 24.0 * s);
        let mut y = r.bottom + 8.0 * s;
        if y + lh > h {
            y = (r.bottom.min(h) - lh - 8.0 * s).max(0.0);
        }
        let x = (r.right - lw).clamp(4.0 * s, (w - lw - 4.0 * s).max(4.0 * s));
        let b = D2D_RECT_F { left: x, top: y, right: x + lw, bottom: y + lh };
        self.panel(b, 6.0 * s)?;
        let f = self.format(w!("Segoe UI Variable Text"), 12.5 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
        self.text(&label, &f, b, &self.brush(TEXT, 1.0)?);
        Ok(())
    }

    fn magnifier(&self, st: &State, swatch: Option<[u8; 4]>, accent: Rgb) -> Result<()> {
        const N: f32 = 17.0;
        let s = self.scale;
        let (w, h) = self.size;
        let (cx, cy) = ((st.cursor.0 - self.origin.0) as f32, (st.cursor.1 - self.origin.1) as f32);
        let cell = (8.0 * s).round();
        let side = cell * N;
        let foot = 44.0 * s;
        let gap = 22.0 * s;
        let x = if cx + gap + side + 8.0 * s > w { cx - gap - side } else { cx + gap };
        let y = if cy + gap + side + foot + 8.0 * s > h { cy - gap - side - foot } else { cy + gap };
        let (x, y) = (x.round(), y.round());
        let outer = D2D_RECT_F { left: x - 4.0 * s, top: y - 4.0 * s, right: x + side + 4.0 * s, bottom: y + side + foot };
        self.panel(outer, 8.0 * s)?;
        let dst = D2D_RECT_F { left: x, top: y, right: x + side, bottom: y + side };
        let half = (N / 2.0).floor();
        let src = D2D_RECT_F { left: cx - half, top: cy - half, right: cx + half + 1.0, bottom: cy + half + 1.0 };
        unsafe {
            let c = &self.ctx;
            c.FillRectangle(&dst, &self.brush((0, 0, 0), 1.0)?);
            // Clip to the frame at screen edges, keeping the centre pixel centred.
            let clip = D2D_RECT_F { left: src.left.max(0.0), top: src.top.max(0.0), right: src.right.min(w), bottom: src.bottom.min(h) };
            let d = D2D_RECT_F {
                left: x + (clip.left - src.left) * cell,
                top: y + (clip.top - src.top) * cell,
                right: x + (clip.right - src.left) * cell,
                bottom: y + (clip.bottom - src.top) * cell,
            };
            c.DrawBitmap(&self.frame, Some(&d), 1.0, D2D1_INTERPOLATION_MODE_NEAREST_NEIGHBOR, Some(&clip), None);
            let line = self.brush(accent, 0.55)?;
            let mid = half * cell + cell / 2.0;
            c.DrawLine(Vector2 { X: x + mid, Y: y }, Vector2 { X: x + mid, Y: y + half * cell }, &line, 1.0, None);
            c.DrawLine(Vector2 { X: x + mid, Y: y + (half + 1.0) * cell }, Vector2 { X: x + mid, Y: y + side }, &line, 1.0, None);
            c.DrawLine(Vector2 { X: x, Y: y + mid }, Vector2 { X: x + half * cell, Y: y + mid }, &line, 1.0, None);
            c.DrawLine(Vector2 { X: x + (half + 1.0) * cell, Y: y + mid }, Vector2 { X: x + side, Y: y + mid }, &line, 1.0, None);
            let px = D2D_RECT_F { left: x + half * cell, top: y + half * cell, right: x + (half + 1.0) * cell, bottom: y + (half + 1.0) * cell };
            c.DrawRectangle(&px, &self.brush((255, 255, 255), 1.0)?, 1.5 * s, None);

            let f = self.format(w!("Segoe UI Variable Text"), 12.0 * s, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let small = self.format(w!("Segoe UI Variable Text"), 11.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
            f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            small.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)?;
            let ty = y + side + 3.0 * s;
            if let Some(p) = swatch {
                let sw = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F { left: x + 4.0 * s, top: ty + 5.0 * s, right: x + 30.0 * s, bottom: ty + 31.0 * s },
                    radiusX: 5.0 * s,
                    radiusY: 5.0 * s,
                };
                c.FillRoundedRectangle(&sw, &self.brush((p[0], p[1], p[2]), 1.0)?);
                c.DrawRoundedRectangle(&sw, &self.brush((255, 255, 255), 0.25)?, 1.0, None);
                let l = D2D_RECT_F { left: x + 38.0 * s, top: ty + 1.0 * s, right: x + side, bottom: ty + 19.0 * s };
                self.text(&hex(p), &f, l, &self.brush(TEXT, 1.0)?);
            }
            let l = D2D_RECT_F { left: x + 38.0 * s, top: ty + 18.0 * s, right: x + side, bottom: ty + 35.0 * s };
            self.text("C copies color", &small, l, &self.brush(MUTED, 1.0)?);
        }
        Ok(())
    }

    fn toolbar(&self, st: &State, accent: Rgb) -> Result<()> {
        let mon = st.monitors[st.bar_monitor];
        let (btns, bar) = bar_layout(mon, self.scale);
        let s = (bar.bottom - bar.top) / 48.0;
        self.panel(bar, 12.0 * s)?;
        let icon = self.format(w!("Segoe Fluent Icons"), 15.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
        let text = self.format(w!("Segoe UI Variable Text"), 13.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
        unsafe { text.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING)? };
        let mut right = 0.0;
        for (i, (b, glyph, label, r)) in btns.iter().enumerate() {
            if i > 0 && r.left - right > 6.0 * s {
                let x = (r.left + right) / 2.0;
                unsafe {
                    self.ctx.DrawLine(
                        Vector2 { X: x, Y: bar.top + 13.0 * s },
                        Vector2 { X: x, Y: bar.bottom - 13.0 * s },
                        &self.brush((255, 255, 255), if self.linear { 0.05 } else { 0.18 })?,
                        1.0,
                        None,
                    )
                };
            }
            right = r.right;
            let on = match b {
                Button::Image => st.media == Media::Image,
                Button::Gif => st.media == Media::Gif,
                Button::Text => st.media == Media::Text,
                Button::Area => st.pick == Pick::Area,
                Button::Window => st.pick == Pick::Window,
                Button::Screen => st.pick == Pick::Screen,
                _ => false,
            };
            let enabled = *b != Button::Repeat || st.last.is_some();
            let rr = D2D1_ROUNDED_RECT { rect: *r, radiusX: 8.0 * s, radiusY: 8.0 * s };
            if on {
                unsafe { self.ctx.FillRoundedRectangle(&rr, &self.brush(accent, 1.0)?) };
            } else if st.hover == Some(*b) && enabled {
                unsafe { self.ctx.FillRoundedRectangle(&rr, &self.brush((255, 255, 255), if self.linear { 0.05 } else { 0.12 })?) };
            }
            let fg = self.brush(if on { (12, 14, 20) } else { TEXT }, if enabled { 1.0 } else { 0.3 })?;
            let ir = D2D_RECT_F { left: r.left, top: r.top, right: r.left + 36.0 * s, bottom: r.bottom };
            self.text(glyph, &icon, if label.is_empty() { *r } else { ir }, &fg);
            if !label.is_empty() {
                self.text(label, &text, D2D_RECT_F { left: r.left + 33.0 * s, ..*r }, &fg);
            }
        }
        let hint = match (st.pick, st.media) {
            (Pick::Area, Media::Image) => "Drag to select an area, or click a window.  Esc cancels",
            (Pick::Area, Media::Gif) => "Drag the area to record, or click a window.  Esc cancels",
            (Pick::Area, Media::Text) => "Drag over the text to copy, or click a window.  Esc cancels",
            (Pick::Window, _) => "Click a window.  Esc cancels",
            (Pick::Screen, _) => "Click a screen.  Esc cancels",
        };
        let small = self.format(w!("Segoe UI Variable Text"), 12.0 * s, DWRITE_FONT_WEIGHT_NORMAL)?;
        let cx = (bar.left + bar.right) / 2.0;
        let half = (hint.len() as f32 * 3.15 + 14.0) * s;
        let hr = D2D_RECT_F { left: cx - half, top: bar.bottom + 8.0 * s, right: cx + half, bottom: bar.bottom + 32.0 * s };
        self.panel(hr, 8.0 * s)?;
        self.text(hint, &small, hr, &self.brush(MUTED, 1.0)?);
        Ok(())
    }
}

pub fn hex(p: [u8; 4]) -> String {
    format!("#{:02X}{:02X}{:02X}", p[0], p[1], p[2])
}

fn bitmap_props(f: RawFormat, options: D2D1_BITMAP_OPTIONS) -> D2D1_BITMAP_PROPERTIES1 {
    D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: if f == RawFormat::ScRgb16F { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM },
            // Screens have no transparency, and the alpha of captured frames is not guaranteed to be 1.
            alphaMode: D2D1_ALPHA_MODE_IGNORE,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: options,
        ..Default::default()
    }
}

pub fn dwrite() -> Result<IDWriteFactory> {
    Ok(unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? })
}

/// Draws one monitor's overlay into memory. Used by the visual checks in `examples/`.
pub fn render_offscreen(f: &Frame, st: &State, index: usize, scale: f32, swatch: Option<[u8; 4]>) -> Result<Image8> {
    let p = Painter::new(&f.gpu, f, &dwrite()?, (st.monitors[index].l, st.monitors[index].t), scale)?;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: f.w,
        Height: f.h,
        MipLevels: 1,
        ArraySize: 1,
        Format: if f.format == RawFormat::ScRgb16F { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM },
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    unsafe {
        let mut t = None;
        f.gpu.device.CreateTexture2D(&desc, None, Some(&mut t))?;
        let t = t.context("no texture")?;
        let surface: IDXGISurface = t.cast()?;
        let target = p.ctx.CreateBitmapFromDxgiSurface(
            &surface,
            Some(&bitmap_props(f.format, D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)),
        )?;
        p.draw(&target, st, index, swatch)?;
        let raw = crate::capture::read_texture(&f.gpu, &t, RectI::new(0, 0, f.w as i32, f.h as i32), f.format)?;
        Ok(ToneMapper::new(f.white, f.max_nits, 0.75).convert(&raw))
    }
}

struct Pane {
    hwnd: HWND,
    mon: Monitor,
    frame: Frame,
    swap: IDXGISwapChain1,
    target: ID2D1Bitmap1,
    painter: Painter,
}

impl Drop for Pane {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

thread_local! {
    static CURSOR: Cell<isize> = const { Cell::new(0) };
    static HAD_FOCUS: Cell<bool> = const { Cell::new(false) };
}

/// The overlay window while one is open, else 0. The keyboard hook sends Esc here, so it works even if
/// Windows refuses to give the overlay the keyboard focus.
pub static OPEN: AtomicIsize = AtomicIsize::new(0);

const MSG_CANCEL: u32 = WM_APP + 20;
const MSG_DISPLAY: u32 = WM_APP + 21;

/// Clears `OPEN` however the overlay ends.
struct Opened;

impl Opened {
    fn new(h: HWND) -> Opened {
        OPEN.store(h.0 as isize, Relaxed);
        Opened
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        OPEN.store(0, Relaxed);
    }
}

/// Windows only lets a program come to the front if it received the last input. An empty mouse event counts.
fn take_focus(h: HWND) {
    unsafe {
        for _ in 0..4 {
            let _ = SetForegroundWindow(h);
            if GetForegroundWindow() == h {
                break;
            }
            SendInput(&[INPUT { r#type: INPUT_MOUSE, ..Default::default() }], size_of::<INPUT>() as i32);
        }
        let _ = SetFocus(Some(h));
    }
}

unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match m {
        WM_SETCURSOR => {
            unsafe { SetCursor(Some(HCURSOR(CURSOR.get() as *mut _))) };
            LRESULT(1)
        }
        WM_ACTIVATEAPP => {
            // Something else came to the front, for example through Alt+Tab.
            if w.0 != 0 {
                HAD_FOCUS.set(true);
            } else if HAD_FOCUS.get() {
                unsafe {
                    let _ = PostMessageW(Some(h), MSG_CANCEL, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            unsafe {
                let _ = PostMessageW(Some(h), MSG_DISPLAY, WPARAM(0), LPARAM(0));
            }
            LRESULT(0)
        }
        // Positions are already exact physical pixels.
        WM_DPICHANGED | WM_CLOSE => LRESULT(0),
        WM_ERASEBKGND => LRESULT(1),
        _ => unsafe { DefWindowProcW(h, m, w, l) },
    }
}

fn set_cursor(id: PCWSTR) {
    unsafe {
        if let Ok(c) = LoadCursorW(None, id)
            && CURSOR.replace(c.0 as isize) != c.0 as isize
        {
            SetCursor(Some(c));
        }
    }
}

impl Pane {
    fn new(cap: &Capturer, mon: Monitor, dw: &IDWriteFactory) -> Result<Pane> {
        let frame = cap.capture(&mon)?;
        let r = mon.rect;
        unsafe {
            let inst: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = w!("HDRSnapOverlay");
            let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: inst, lpszClassName: class, ..Default::default() };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class,
                w!("HDRSnap selection"),
                WS_POPUP,
                r.l,
                r.t,
                r.w(),
                r.h(),
                None,
                None,
                Some(inst),
                None,
            )?;
            // Without this Windows treats the overlay as a full-screen game (focus assist, taskbar changes).
            let _ = SetPropW(hwnd, w!("NonRudeHWND"), Some(HANDLE(1 as *mut _)));
            set_dwm_u32(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, 1);
            set_dwm_u32(hwnd, DWMWA_CLOAK, 1);
            let format = if frame.format == RawFormat::ScRgb16F { DXGI_FORMAT_R16G16B16A16_FLOAT } else { DXGI_FORMAT_B8G8R8A8_UNORM };
            let made: Result<Pane> = (|| {
                let dxgi: IDXGIDevice = mon.gpu.device.cast()?;
                let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: frame.w,
                    Height: frame.h,
                    Format: format,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    ..Default::default()
                };
                let swap = factory.CreateSwapChainForHwnd(&mon.gpu.device, hwnd, &desc, None, None)?;
                // No Alt+Enter switch to exclusive full screen.
                let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES);
                if frame.format == RawFormat::ScRgb16F {
                    swap.cast::<IDXGISwapChain3>()?.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709)?;
                }
                let painter = Painter::new(&mon.gpu, &frame, dw, (r.l, r.t), mon.scale())?;
                let surface: IDXGISurface = swap.GetBuffer(0)?;
                let target = painter.ctx.CreateBitmapFromDxgiSurface(
                    &surface,
                    Some(&bitmap_props(frame.format, D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)),
                )?;
                Ok(Pane { hwnd, mon, frame, swap, target, painter })
            })();
            if made.is_err() {
                let _ = DestroyWindow(hwnd);
            }
            made
        }
    }

    fn present(&self, st: &State, index: usize, swatch: Option<[u8; 4]>) -> Result<()> {
        self.painter.draw(&self.target, st, index, swatch)?;
        unsafe { self.swap.Present(0, DXGI_PRESENT(0)).ok()? };
        Ok(())
    }
}

/// Top-level windows from front to back that a user would recognise as windows.
fn list_windows() -> Vec<WinInfo> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        unsafe {
            let out = &mut *(l.0 as *mut Vec<WinInfo>);
            if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
                return true.into();
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            if cloaked != 0 || ex & WS_EX_TRANSPARENT.0 != 0 {
                return true.into();
            }
            let mut alpha = 255u8;
            if ex & WS_EX_LAYERED.0 != 0 {
                let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
                if GetLayeredWindowAttributes(h, None, Some(&mut alpha), Some(&mut flags)).is_ok()
                    && flags.contains(LWA_ALPHA)
                    && alpha == 0
                {
                    return true.into();
                }
            }
            // Not in the frozen picture, so not something to click on. HDRSnap's own preview is one of these.
            let mut affinity = 0u32;
            if GetWindowDisplayAffinity(h, &mut affinity).is_ok() && affinity == WDA_EXCLUDEFROMCAPTURE.0 {
                return true.into();
            }
            let mut name = [0u16; 64];
            let n = GetClassNameW(h, &mut name) as usize;
            let class = String::from_utf16_lossy(&name[..n]);
            // The desktop itself: clicking it means the whole monitor.
            if matches!(class.as_str(), "Progman" | "WorkerW") {
                return true.into();
            }
            let rect = window_bounds(h);
            if rect.w() >= 8 && rect.h() >= 8 {
                out.push(WinInfo { hwnd: h.0 as isize, rect });
            }
            true.into()
        }
    }
    let mut out: Vec<WinInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut out as *mut _ as isize));
    }
    out
}

/// Tone-maps the wanted desktop area out of the frozen frames, joining monitors where needed.
fn crop_frames(panes: &[(&Frame, RectI)], rect: RectI, knee: f32) -> Result<Image8> {
    if rect.is_empty() {
        bail!("empty selection");
    }
    let mut out = Image8::from_px(rect.w() as u32, rect.h() as u32, [0, 0, 0, 255].repeat((rect.w() * rect.h()) as usize));
    for (f, m) in panes {
        let part = rect.intersect(m);
        if !part.is_empty() {
            let raw = f.read(part.offset(-m.l, -m.t))?;
            let img = ToneMapper::new(f.white, f.max_nits, knee).convert(&raw);
            if (img.w, img.h) == (out.w, out.h) {
                return Ok(img);
            }
            out.blit(&img, part.l - rect.l, part.t - rect.t);
        }
    }
    Ok(out)
}

/// Captures a known desktop area straight away, without showing anything.
pub fn capture_rect(cap: &Capturer, rect: RectI, knee: f32) -> Result<Image8> {
    let mons = cap.monitors()?;
    let mut frames = Vec::new();
    for m in mons.iter().filter(|m| !m.rect.intersect(&rect).is_empty()) {
        frames.push((cap.capture(m)?, m.rect));
    }
    if frames.is_empty() {
        bail!("that area is no longer on any screen");
    }
    let bounds = mons.iter().fold(RectI::default(), |a, m| a.union(&m.rect));
    let refs: Vec<_> = frames.iter().map(|(f, r)| (f, *r)).collect();
    crop_frames(&refs, rect.intersect(&bounds), knee)
}

fn magnify(m: Magnifier) -> bool {
    match m {
        Magnifier::Always => true,
        // The key itself, not what this window was told: the overlay may be without the keyboard focus.
        Magnifier::WithCtrl => unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) < 0 },
        Magnifier::Never => false,
    }
}

/// Freezes the screen and lets the user choose. Blocks the calling thread, which must own a message queue.
pub fn run(cap: &Capturer, opt: &Options) -> Result<Outcome> {
    let windows = list_windows();
    let dw = dwrite()?;
    HAD_FOCUS.set(false);
    // One screen that cannot be captured must not take the others down with it.
    let (mut panes, mut problem) = (Vec::new(), None);
    for m in cap.monitors()? {
        match Pane::new(cap, m, &dw) {
            Ok(p) => panes.push(p),
            Err(e) => problem = Some(e),
        }
    }
    if panes.is_empty() {
        return Err(problem.unwrap_or_else(|| anyhow::anyhow!("no screen found")));
    }
    let monitors: Vec<RectI> = panes.iter().map(|p| p.mon.rect).collect();
    let mut st = State {
        media: opt.media,
        pick: Pick::Area,
        cursor: cursor_pos(),
        drag_from: None,
        hover: None,
        bar_monitor: 0,
        last: opt.last.filter(|r| monitors.iter().any(|m| m.intersect(r) == *r) || opt.media != Media::Gif),
        monitors,
        windows,
        magnify: magnify(opt.magnifier),
    };
    st.last = st.last.filter(|r| st.desktop().intersect(r) == *r);
    st.bar_monitor = st.monitor_at(st.cursor);
    set_cursor(IDC_CROSS);

    let swatch = |st: &State| -> Option<[u8; 4]> {
        let i = st.monitors.iter().position(|m| m.contains(st.cursor.0, st.cursor.1))?;
        let (f, m) = (&panes[i].frame, st.monitors[i]);
        let (x, y) = (st.cursor.0 - m.l, st.cursor.1 - m.t);
        let raw = f.read(RectI::new(x, y, x + 1, y + 1)).ok()?;
        Some(ToneMapper::single_pixel(f.white, &raw))
    };
    let draw = |st: &State| -> Result<()> {
        let sw = if st.pick == Pick::Area && st.magnify { swatch(st) } else { None };
        panes.iter().enumerate().try_for_each(|(i, p)| p.present(st, i, sw))
    };

    // Paint while hidden, then reveal all monitors at once.
    for p in &panes {
        unsafe {
            let r = p.mon.rect;
            let _ = SetWindowPos(p.hwnd, Some(HWND_TOPMOST), r.l, r.t, r.w(), r.h(), SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }
    draw(&st)?;
    unsafe {
        let _ = DwmFlush();
        for p in &panes {
            set_dwm_u32(p.hwnd, DWMWA_CLOAK, 0);
        }
    }
    let _opened = Opened::new(panes[st.bar_monitor].hwnd);
    take_focus(panes[st.bar_monitor].hwnd);

    let shoot = |st: &State, target: Target| -> Result<Outcome> {
        let rect = match &target {
            Target::Rect(r) => *r,
            Target::Window(i) => st.windows[*i].rect,
        };
        if st.media == Media::Gif {
            let mid = ((rect.l + rect.r) / 2, (rect.t + rect.b) / 2);
            let i = if matches!(target, Target::Window(_)) { st.monitor_at(st.cursor) } else { st.monitor_at(mid) };
            return Ok(Outcome::Gif { monitor: panes[i].mon.name.clone(), rect: rect.intersect(&st.monitors[i]) });
        }
        let done = if st.media == Media::Text { Outcome::Text } else { Outcome::Image };
        if let Target::Window(i) = target
            && st.is_covered(i)
        {
            // Ask Windows for the window itself so whatever overlaps it does not end up in the picture.
            let hwnd = HWND(st.windows[i].hwnd as *mut _);
            // Brightness follows the screen Windows assigns the window to, which may not be the one clicked.
            let home = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let p = panes.iter().find(|p| p.mon.handle == home).unwrap_or(&panes[st.monitor_at(st.cursor)]);
            let direct = cap.capture_window(hwnd, &p.mon).and_then(|f| {
                let raw = f.read(RectI::new(0, 0, f.w as i32, f.h as i32))?;
                let tm = ToneMapper::new(f.white, f.max_nits, opt.knee);
                let mut img = tm.convert(&raw);
                tm.apply_corner_alpha(&raw, &mut img, (10.0 * p.mon.scale()) as u32);
                Ok(img)
            });
            if let Ok(img) = direct {
                return Ok(done(img, rect.intersect(&st.desktop())));
            }
        }
        let rect = rect.intersect(&st.desktop());
        let frames: Vec<_> = panes.iter().map(|p| (&p.frame, p.mon.rect)).collect();
        Ok(done(crop_frames(&frames, rect, opt.knee)?, rect))
    };

    let bar_scale = panes[st.bar_monitor].mon.scale();
    let mut dirty = false;
    let mut pressed_button = None;
    loop {
        let mut msg = MSG::default();
        unsafe {
            if !PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if dirty {
                    st.magnify = magnify(opt.magnifier);
                    draw(&st)?;
                    dirty = false;
                } else {
                    let _ = WaitMessage();
                }
                continue;
            }
        }
        if msg.message == WM_QUIT {
            unsafe { PostQuitMessage(msg.wParam.0 as i32) };
            return Ok(Outcome::Cancelled);
        }
        if msg.message == WM_HOTKEY {
            continue; // Already open.
        }
        if !panes.iter().any(|p| p.hwnd == msg.hwnd) {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            continue;
        }
        match msg.message {
            MSG_CANCEL => return Ok(Outcome::Cancelled),
            MSG_DISPLAY => {
                // The frozen picture no longer matches the screens.
                let now = cap.monitors()?;
                if !panes.iter().all(|p| now.iter().any(|m| m.name == p.mon.name && m.rect == p.mon.rect && m.hdr == p.mon.hdr)) {
                    return Ok(Outcome::Cancelled);
                }
            }
            WM_MOUSEMOVE => {
                // The release got lost, for example because a security prompt interrupted the drag.
                if st.drag_from.is_some() && msg.wParam.0 & 1 == 0 {
                    st.drag_from = None;
                }
                // Always use the live position: moves can be merged and span monitors.
                st.cursor = cursor_pos();
                st.hover = if st.drag_from.is_none() { hit_bar(&st, bar_scale) } else { None };
                let arrow = st.drag_from.is_none() && over_bar(&st, bar_scale);
                set_cursor(if arrow { IDC_ARROW } else { IDC_CROSS });
                dirty = true;
            }
            WM_LBUTTONDOWN => {
                st.cursor = (msg.pt.x, msg.pt.y);
                if over_bar(&st, bar_scale) {
                    pressed_button = hit_bar(&st, bar_scale);
                } else if st.pick == Pick::Area {
                    st.drag_from = Some(st.cursor);
                    unsafe { SetCapture(msg.hwnd) };
                }
                dirty = true;
            }
            WM_LBUTTONUP => {
                st.cursor = (msg.pt.x, msg.pt.y);
                if st.drag_from.is_none() && (over_bar(&st, bar_scale) || pressed_button.is_some()) {
                    let hit = hit_bar(&st, bar_scale).filter(|b| pressed_button == Some(*b));
                    pressed_button = None;
                    match hit {
                        Some(Button::Image) => st.media = Media::Image,
                        Some(Button::Gif) => st.media = Media::Gif,
                        Some(Button::Text) => st.media = Media::Text,
                        Some(Button::Area) => st.pick = Pick::Area,
                        Some(Button::Window) => st.pick = Pick::Window,
                        Some(Button::Screen) => st.pick = Pick::Screen,
                        Some(Button::Repeat) => {
                            if let Some(r) = st.last {
                                return shoot(&st, Target::Rect(r));
                            }
                        }
                        Some(Button::Delay(secs)) => return Ok(Outcome::Delay { secs, media: st.media }),
                        Some(Button::Close) => return Ok(Outcome::Cancelled),
                        None => {}
                    }
                    dirty = true;
                    continue;
                }
                if st.pick == Pick::Area && st.drag_from.is_none() {
                    continue; // The press started before the overlay opened.
                }
                unsafe {
                    let _ = ReleaseCapture();
                }
                let t = st.target();
                if st.target_rect().is_empty() {
                    st.drag_from = None;
                    dirty = true;
                    continue;
                }
                return shoot(&st, t);
            }
            WM_RBUTTONUP => {
                // Right click drops the current drag first, then closes.
                if st.drag_from.take().is_none() {
                    return Ok(Outcome::Cancelled);
                }
                unsafe {
                    let _ = ReleaseCapture();
                }
                dirty = true;
            }
            WM_KEYDOWN => {
                let key = VIRTUAL_KEY(msg.wParam.0 as u16);
                let step = if unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0 { 10 } else { 1 };
                let nudge = |dx: i32, dy: i32| unsafe {
                    let (x, y) = cursor_pos();
                    let _ = SetCursorPos(x + dx, y + dy);
                };
                match key {
                    VK_ESCAPE => return Ok(Outcome::Cancelled),
                    VK_RETURN => return shoot(&st, st.target()),
                    VK_LEFT => nudge(-step, 0),
                    VK_RIGHT => nudge(step, 0),
                    VK_UP => nudge(0, -step),
                    VK_DOWN => nudge(0, step),
                    VK_G => st.media = if st.media == Media::Gif { Media::Image } else { Media::Gif },
                    VK_T => st.media = if st.media == Media::Text { Media::Image } else { Media::Text },
                    VK_F => return shoot(&st, Target::Rect(st.monitors[st.monitor_at(st.cursor)])),
                    VK_R => {
                        if let Some(r) = st.last {
                            return shoot(&st, Target::Rect(r));
                        }
                    }
                    VK_C => {
                        if let Some(p) = swatch(&st) {
                            return Ok(Outcome::ColorCopied(hex(p)));
                        }
                    }
                    _ => {}
                }
                dirty = true;
            }
            // Pressing Ctrl is covered by the keys above.
            WM_KEYUP if msg.wParam.0 == VK_CONTROL.0 as usize => dirty = true,
            _ => unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            media: Media::Image,
            pick: Pick::Area,
            cursor: (100, 100),
            drag_from: None,
            hover: None,
            bar_monitor: 0,
            monitors: vec![RectI::new(0, 0, 1920, 1080), RectI::new(1920, -200, 4480, 1240)],
            windows: vec![
                WinInfo { hwnd: 1, rect: RectI::new(50, 50, 400, 300) },
                WinInfo { hwnd: 2, rect: RectI::new(0, 0, 1000, 800) },
                WinInfo { hwnd: 3, rect: RectI::new(1200, 0, 1500, 300) },
            ],
            last: None,
            magnify: true,
        }
    }

    #[test]
    fn click_takes_front_window_and_desktop_takes_monitor() {
        let mut s = state();
        assert!(matches!(s.target(), Target::Window(0)));
        s.cursor = (900, 700);
        assert!(matches!(s.target(), Target::Window(1)));
        assert!(s.is_covered(1) && !s.is_covered(0) && !s.is_covered(2));
        s.cursor = (3000, 900);
        assert_eq!(s.target_rect(), s.monitors[1]);
    }

    #[test]
    fn drag_spans_monitors_except_for_gifs() {
        let mut s = state();
        s.drag_from = Some((1800, 500));
        s.cursor = (2099, 599);
        assert_eq!(s.target_rect(), RectI::new(1800, 500, 2100, 600));
        s.media = Media::Text;
        assert_eq!(s.target_rect(), RectI::new(1800, 500, 2100, 600));
        s.media = Media::Gif;
        assert_eq!(s.target_rect(), RectI::new(1800, 500, 1920, 600));
    }

    #[test]
    fn tiny_drag_counts_as_click() {
        let mut s = state();
        s.drag_from = Some((100, 100));
        s.cursor = (102, 101);
        assert!(matches!(s.target(), Target::Window(0)));
    }

    #[test]
    fn toolbar_fits_and_buttons_do_not_overlap() {
        for (w, scale) in [(1280, 1.0), (1920, 1.5), (3840, 1.0), (1366, 2.0)] {
            let (b, bar) = bar_layout(RectI::new(0, 0, w, 900), scale);
            assert!(bar.left >= 0.0 && bar.right <= w as f32);
            assert!(b.windows(2).all(|p| p[0].3.right <= p[1].3.left));
            assert!(b.last().unwrap().3.right <= bar.right);
        }
    }
}
