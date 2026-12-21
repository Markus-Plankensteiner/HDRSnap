//! Draws a picture with its annotations. The editor view and the exported file use the same code, so what
//! you see is what gets saved.

use crate::annotate::*;
use crate::image8::Image8;
use anyhow::Result;
use std::cell::RefCell;
use std::ffi::c_void;
use std::rc::Rc;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::core::*;
use windows_numerics::{Matrix3x2, Vector2};

pub const FONT: &str = "Segoe UI";

/// How image pixels land on the output: `out = (image - origin) * zoom + offset`.
#[derive(Clone, Copy, Debug)]
pub struct View {
    pub w: u32,
    pub h: u32,
    pub zoom: f32,
    pub origin: Pt,
    pub offset: Pt,
}

#[derive(Clone, Copy, Default)]
pub struct Extras<'a> {
    /// Screen pixels per interface pixel. Zero draws no selection frame, crop shade or checkerboard.
    pub ui_scale: f32,
    pub selected: Option<u64>,
    pub cropping: bool,
    /// Item and current content of the text being typed. The text field on top shows the letters, everything
    /// around them is drawn here, so typing already looks like the result.
    pub typing: Option<(u64, &'a str)>,
}

/// Collects the shapes of all letters of a text layout.
#[implement(IDWriteTextRenderer)]
struct Letters {
    factory: ID2D1Factory1,
    shapes: Rc<RefCell<Vec<Option<ID2D1Geometry>>>>,
}

impl IDWritePixelSnapping_Impl for Letters_Impl {
    fn IsPixelSnappingDisabled(&self, _: *const c_void) -> windows::core::Result<BOOL> {
        Ok(true.into())
    }
    fn GetCurrentTransform(&self, _: *const c_void, m: *mut DWRITE_MATRIX) -> windows::core::Result<()> {
        unsafe { *m = DWRITE_MATRIX { m11: 1.0, m22: 1.0, ..Default::default() } };
        Ok(())
    }
    fn GetPixelsPerDip(&self, _: *const c_void) -> windows::core::Result<f32> {
        Ok(1.0)
    }
}

impl IDWriteTextRenderer_Impl for Letters_Impl {
    fn DrawGlyphRun(&self, _: *const c_void, x: f32, y: f32, _: DWRITE_MEASURING_MODE, run: *const DWRITE_GLYPH_RUN, _: *const DWRITE_GLYPH_RUN_DESCRIPTION, _: Ref<IUnknown>) -> windows::core::Result<()> {
        unsafe {
            let run = &*run;
            let Some(face) = run.fontFace.as_ref() else { return Ok(()) };
            let g = self.factory.CreatePathGeometry()?;
            let sink = g.Open()?;
            let some = |p: *const DWRITE_GLYPH_OFFSET| (!p.is_null()).then_some(p);
            let advances = (!run.glyphAdvances.is_null()).then_some(run.glyphAdvances);
            let backwards = run.bidiLevel % 2 == 1;
            face.GetGlyphRunOutline(run.fontEmSize, run.glyphIndices, advances, some(run.glyphOffsets), run.glyphCount, run.isSideways.as_bool(), backwards, &sink)?;
            sink.Close()?;
            let place = Matrix3x2 { M11: 1.0, M12: 0.0, M21: 0.0, M22: 1.0, M31: x, M32: y };
            let g = self.factory.CreateTransformedGeometry(&g, &place)?;
            self.shapes.borrow_mut().push(Some(g.cast()?));
        }
        Ok(())
    }
    fn DrawUnderline(&self, _: *const c_void, _: f32, _: f32, _: *const DWRITE_UNDERLINE, _: Ref<IUnknown>) -> windows::core::Result<()> {
        Ok(())
    }
    fn DrawStrikethrough(&self, _: *const c_void, _: f32, _: f32, _: *const DWRITE_STRIKETHROUGH, _: Ref<IUnknown>) -> windows::core::Result<()> {
        Ok(())
    }
    fn DrawInlineObject(&self, _: *const c_void, _: f32, _: f32, _: Ref<IDWriteInlineObject>, _: BOOL, _: BOOL, _: Ref<IUnknown>) -> windows::core::Result<()> {
        Ok(())
    }
}

pub struct Renderer {
    d2d: ID2D1Factory1,
    wic: IWICImagingFactory,
    dwrite: IDWriteFactory,
    round: ID2D1StrokeStyle,
    /// Draws letters from their exact shapes, so they fit their outline to a fraction of a pixel.
    exact: IDWriteRenderingParams,
    /// Hidden areas are costly to compute and rarely change. Keyed by everything they depend on.
    patches: RefCell<Vec<(PatchKey, Image8)>>,
    /// The last base picture averaged down for zoomed-out views: (picture, factor).
    reduced: RefCell<Option<((u64, u32), Image8)>>,
}

thread_local! {
    static SHARED: RefCell<Option<Renderer>> = const { RefCell::new(None) };
}

/// Runs `f` with this thread's renderer, creating it on first use.
pub fn with_renderer<T>(f: impl FnOnce(&Renderer) -> Result<T>) -> Result<T> {
    SHARED.with(|s| {
        if s.borrow().is_none() {
            *s.borrow_mut() = Some(Renderer::new()?);
        }
        f(s.borrow().as_ref().unwrap())
    })
}

/// Frees this thread's renderer. The main thread has to do this before the program ends, because graphics
/// drivers crash when their devices are only released while Windows takes the process down.
pub fn release() {
    SHARED.with(|s| drop(s.take()));
}

type PatchKey = (u64, [i32; 4], u8, u32);
const PATCH_BYTES: usize = 150_000_000;

impl Renderer {
    pub fn new() -> Result<Renderer> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let d2d: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None)?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let round = d2d.cast::<ID2D1Factory>()?.CreateStrokeStyle(
                &D2D1_STROKE_STYLE_PROPERTIES {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 10.0,
                    dashStyle: D2D1_DASH_STYLE_SOLID,
                    dashOffset: 0.0,
                },
                None,
            )?;
            let exact = dwrite.CreateCustomRenderingParams(1.8, 0.0, 0.0, DWRITE_PIXEL_GEOMETRY_FLAT, DWRITE_RENDERING_MODE_OUTLINE)?;
            Ok(Renderer { d2d, wic, dwrite, round, exact, patches: RefCell::new(Vec::new()), reduced: RefCell::new(None) })
        }
    }

    fn layout(&self, text: &str, size: f32) -> Result<IDWriteTextLayout> {
        unsafe {
            let f = self.dwrite.CreateTextFormat(
                &HSTRING::from(FONT),
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                text_px(size),
                w!("en-us"),
            )?;
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let w: Vec<u16> = text.encode_utf16().collect();
            Ok(self.dwrite.CreateTextLayout(&w, &f, 100_000.0, 100_000.0)?)
        }
    }

    pub fn measure(&self, text: &str, size: f32) -> (f32, f32) {
        let m = self.layout(text, size).and_then(|l| unsafe {
            let mut m = DWRITE_TEXT_METRICS::default();
            l.GetMetrics(&mut m)?;
            Ok(m)
        });
        m.map(|m| (m.widthIncludingTrailingWhitespace, m.height)).unwrap_or((0.0, 0.0))
    }

    /// The finished picture at full size, cropped.
    pub fn export(&self, base: &Image8, base_id: u64, doc: &Content, size: (f32, f32), ms: u32) -> Result<Image8> {
        let r = doc.crop.unwrap_or(RectF::new(0.0, 0.0, size.0, size.1));
        let view = View { w: r.w.max(1.0) as u32, h: r.h.max(1.0) as u32, zoom: 1.0, origin: (r.x, r.y), offset: (0.0, 0.0) };
        self.draw(base, base_id, doc, ms, &view, &Extras::default())
    }

    /// `base_id` tells different pictures (or recording frames) apart for caching.
    pub fn draw(&self, base: &Image8, base_id: u64, doc: &Content, ms: u32, v: &View, ex: &Extras) -> Result<Image8> {
        unsafe {
            let bmp = self.wic.CreateBitmap(v.w.max(1), v.h.max(1), &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let rt = self.d2d.CreateWicBitmapRenderTarget(&bmp, &props)?;
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            rt.BeginDraw();
            rt.Clear(Some(&D2D1_COLOR_F::default()));

            // Upload only what is visible, which keeps zoomed views of large pictures quick.
            let x0 = ((v.origin.0 - v.offset.0 / v.zoom).floor().max(0.0) as u32).min(base.w);
            let y0 = ((v.origin.1 - v.offset.1 / v.zoom).floor().max(0.0) as u32).min(base.h);
            let x1 = ((v.origin.0 + (v.w as f32 - v.offset.0) / v.zoom).ceil().max(0.0) as u32).min(base.w);
            let y1 = ((v.origin.1 + (v.h as f32 - v.offset.1) / v.zoom).ceil().max(0.0) as u32).min(base.h);
            let to_out = Matrix3x2 {
                M11: v.zoom,
                M12: 0.0,
                M21: 0.0,
                M22: v.zoom,
                M31: v.offset.0 - v.origin.0 * v.zoom,
                M32: v.offset.1 - v.origin.1 * v.zoom,
            };
            rt.SetTransform(&to_out);
            if x1 > x0 && y1 > y0 {
                // Average down before a strong reduction, otherwise thin lines and text break up.
                let k = (1.0 / v.zoom).floor().max(1.0) as u32;
                if k > 1 {
                    let mut cache = self.reduced.borrow_mut();
                    if cache.as_ref().is_none_or(|c| c.0 != (base_id, k)) {
                        // Whole blocks only, so the grid lines up; the last partial block is stretched.
                        *cache = Some(((base_id, k), base.resized(base.w.div_ceil(k), base.h.div_ceil(k))));
                    }
                    let small = &cache.as_ref().unwrap().1;
                    let (fx, fy) = (base.w as f32 / small.w as f32, base.h as f32 / small.h as f32);
                    let (a, b) = ((x0 as f32 / fx) as u32, (y0 as f32 / fy) as u32);
                    let c = ((x1 as f32 / fx).ceil() as u32).min(small.w);
                    let d = ((y1 as f32 / fy).ceil() as u32).min(small.h);
                    let dst = RectF::new(a as f32 * fx, b as f32 * fy, (c - a) as f32 * fx, (d - b) as f32 * fy);
                    self.picture(&rt, small, (a, b, c, d), dst, false)?;
                } else {
                    let dst = RectF::new(x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32);
                    self.picture(&rt, base, (x0, y0, x1, y1), dst, v.zoom >= 1.0)?;
                }
            }
            for i in doc.items.iter().filter(|i| i.visible_at(ms)) {
                match (ex.typing, &i.shape) {
                    (Some((id, text)), Shape::Text { at, .. }) if id == i.id => {
                        self.text(&rt, *at, text, self.measure(text, i.style.size), i.style, false)?
                    }
                    _ => self.item(&rt, i, base, base_id, v.zoom, ex.ui_scale > 0.0)?,
                }
            }
            if ex.ui_scale > 0.0 {
                self.extras(&rt, doc, (base.w as f32, base.h as f32), v, ex, ms)?;
            }
            rt.EndDraw(None, None)?;

            let mut out = Image8::new(v.w.max(1), v.h.max(1));
            let stride = out.w * 4;
            bmp.CopyPixels(std::ptr::null(), stride, &mut out.px)?;
            for p in out.px.chunks_exact_mut(4) {
                p.swap(0, 2);
            }
            Ok(out)
        }
    }

    /// Draws part of an image into `dst` (image coordinates).
    unsafe fn picture(&self, rt: &ID2D1RenderTarget, img: &Image8, (x0, y0, x1, y1): (u32, u32, u32, u32), dst: RectF, crisp: bool) -> Result<()> {
        let (w, h) = (x1 - x0, y1 - y0);
        let mut bgra = vec![0u8; w as usize * h as usize * 4];
        let src = &img.px[(y0 as usize * img.w as usize + x0 as usize) * 4..];
        for (d, s) in bgra.chunks_exact_mut(w as usize * 4).zip(src.chunks(img.w as usize * 4)) {
            for (d, s) in d.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
                d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
            }
        }
        unsafe {
            let b = rt.CreateBitmap(
                D2D_SIZE_U { width: w, height: h },
                Some(bgra.as_ptr() as *const _),
                w * 4,
                &D2D1_BITMAP_PROPERTIES {
                    pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                    dpiX: 96.0,
                    dpiY: 96.0,
                },
            )?;
            let mode = if crisp { D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR } else { D2D1_BITMAP_INTERPOLATION_MODE_LINEAR };
            rt.DrawBitmap(&b, Some(&d2d_rect(&dst)), 1.0, mode, None);
        }
        Ok(())
    }

    unsafe fn item(&self, rt: &ID2D1RenderTarget, i: &Item, base: &Image8, base_id: u64, zoom: f32, keep: bool) -> Result<()> {
        let s = i.style;
        let col = |a: f32| D2D1_COLOR_F {
            r: s.color[0] as f32 / 255.0,
            g: s.color[1] as f32 / 255.0,
            b: s.color[2] as f32 / 255.0,
            a,
        };
        unsafe {
            let brush = rt.CreateSolidColorBrush(&col(1.0), None)?;
            match &i.shape {
                Shape::Line { a, b, arrow } => {
                    let len = (b.0 - a.0).hypot(b.1 - a.1);
                    if len < 0.5 {
                        return Ok(());
                    }
                    if !arrow {
                        rt.DrawLine(vec2(*a), vec2(*b), &brush, s.size, &self.round);
                        return Ok(());
                    }
                    let (ux, uy) = ((b.0 - a.0) / len, (b.1 - a.1) / len);
                    let head = (s.size * 3.2 + 8.0).min(len * 0.6);
                    let half = head * 0.48;
                    let neck = (b.0 - ux * head, b.1 - uy * head);
                    // The shaft ends inside the head so no gap shows.
                    let end = (b.0 - ux * head * 0.7, b.1 - uy * head * 0.7);
                    rt.DrawLine(vec2(*a), vec2(end), &brush, s.size, &self.round);
                    let tri = [*b, (neck.0 - uy * half, neck.1 + ux * half), (neck.0 + uy * half, neck.1 - ux * half)];
                    let g = self.path(&tri, true)?;
                    rt.FillGeometry(&g, &brush, None);
                    rt.DrawGeometry(&g, &brush, s.size * 0.35, &self.round);
                }
                Shape::Box(r) => {
                    let rad = (s.size * 1.2).min(r.w.min(r.h) / 2.0);
                    let rr = D2D1_ROUNDED_RECT { rect: d2d_rect(r), radiusX: rad, radiusY: rad };
                    if s.filled {
                        rt.FillRoundedRectangle(&rr, &brush);
                    } else {
                        rt.DrawRoundedRectangle(&rr, &brush, s.size, None);
                    }
                }
                Shape::Ellipse(r) => {
                    let e = D2D1_ELLIPSE {
                        point: Vector2 { X: r.x + r.w / 2.0, Y: r.y + r.h / 2.0 },
                        radiusX: r.w / 2.0,
                        radiusY: r.h / 2.0,
                    };
                    if s.filled {
                        rt.FillEllipse(&e, &brush);
                    } else {
                        rt.DrawEllipse(&e, &brush, s.size, None);
                    }
                }
                Shape::Pen(p) => {
                    let g = self.path(&smooth(p), false)?;
                    rt.DrawGeometry(&g, &brush, s.size, &self.round);
                }
                Shape::Marker(p) => {
                    // One geometry, so crossing strokes do not darken.
                    let g = self.path(&smooth(p), false)?;
                    let b = rt.CreateSolidColorBrush(&col(0.4), None)?;
                    rt.DrawGeometry(&g, &b, marker_width(s.size), &self.round);
                }
                Shape::Text { at, text, size } => self.text(rt, *at, text, *size, s, true)?,
                Shape::Step { at, n } => {
                    let r = step_radius(s.size);
                    let ink = color(contrast(s.color));
                    let e = D2D1_ELLIPSE { point: vec2(*at), radiusX: r, radiusY: r };
                    rt.FillEllipse(&e, &brush);
                    let ring = rt.CreateSolidColorBrush(&D2D1_COLOR_F { a: 0.9, ..ink }, None)?;
                    rt.DrawEllipse(&e, &ring, r * 0.1, None);
                    let label = n.to_string();
                    let scale = if label.len() > 2 { 0.72 } else if label.len() > 1 { 0.95 } else { 1.15 };
                    let f = self.dwrite.CreateTextFormat(
                        &HSTRING::from(FONT),
                        None,
                        DWRITE_FONT_WEIGHT_BOLD,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        r * scale,
                        w!("en-us"),
                    )?;
                    f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
                    f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                    let w: Vec<u16> = label.encode_utf16().collect();
                    let b = rt.CreateSolidColorBrush(&ink, None)?;
                    // Digits have no descenders, so lift them slightly to look centred.
                    let up = r * scale * 0.05;
                    let bx = D2D_RECT_F { left: at.0 - r, top: at.1 - r - up, right: at.0 + r, bottom: at.1 + r - up };
                    rt.DrawText(&w, &f, &bx, &b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
                }
                Shape::Hide { rect, mode: Hide::Solid } => rt.FillRectangle(&d2d_rect(&whole(rect, base)), &brush),
                Shape::Hide { rect, mode } => {
                    let r = whole(rect, base);
                    if r.w >= 1.0 && r.h >= 1.0 {
                        let ri = [r.x as i32, r.y as i32, r.w as i32, r.h as i32];
                        let key = (base_id, ri, *mode as u8, s.size.to_bits());
                        // The cache must not stay borrowed while a patch is computed: that runs on several
                        // threads, and this one may meanwhile be given another frame to draw.
                        let hit = {
                            let mut cache = self.patches.borrow_mut();
                            cache.iter().position(|(k, _)| *k == key).map(|n| cache.remove(n).1)
                        };
                        let img = hit.unwrap_or_else(|| {
                            let src = base.crop(ri[0], ri[1], ri[2] as u32, ri[3] as u32);
                            if *mode == Hide::Blur { blur(src, s.size) } else { pixelate(&src, s.size) }
                        });
                        // Remove what is below first. Where the picture is see-through, the patch is too, and
                        // the original would shine through it.
                        rt.PushAxisAlignedClip(&d2d_rect(&r), D2D1_ANTIALIAS_MODE_ALIASED);
                        rt.Clear(Some(&D2D1_COLOR_F::default()));
                        rt.PopAxisAlignedClip();
                        self.picture(rt, &img, (0, 0, img.w, img.h), r, zoom >= 1.0)?;
                        // Exports never need a patch twice.
                        if keep {
                            let mut cache = self.patches.borrow_mut();
                            cache.push((key, img));
                            while cache.len() > 1 && cache.iter().map(|c| c.1.px.len()).sum::<usize>() > PATCH_BYTES {
                                cache.remove(0);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// `letters`: false draws only the background or the outline.
    unsafe fn text(&self, rt: &ID2D1RenderTarget, at: Pt, text: &str, size: (f32, f32), s: Style, letters: bool) -> Result<()> {
        unsafe {
            let brush = |c: D2D1_COLOR_F| rt.CreateSolidColorBrush(&c, None);
            let l = self.layout(text, s.size)?;
            let px = text_px(s.size);
            if s.filled {
                let pad = px * 0.28;
                let r = RectF::new(at.0 - pad, at.1 - pad * 0.4, size.0 + pad * 2.0, size.1 + pad * 0.8);
                rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: d2d_rect(&r), radiusX: pad, radiusY: pad }, &brush(color(s.color))?);
            } else if s.outline {
                let shapes = Rc::new(RefCell::new(Vec::new()));
                let collect: IDWriteTextRenderer = Letters { factory: self.d2d.clone(), shapes: shapes.clone() }.into();
                l.Draw(None, &collect, at.0, at.1)?;
                let shapes = shapes.take();
                if !shapes.is_empty() {
                    // One shape for everything, so neighbouring letters share their outline.
                    let all = self.d2d.cast::<ID2D1Factory>()?.CreateGeometryGroup(D2D1_FILL_MODE_WINDING, &shapes)?;
                    // The inner half of the line disappears under the letters.
                    let width = (px * 0.055).max(1.0) * 2.0;
                    rt.DrawGeometry(&all, &brush(color(contrast(s.color)))?, width, &self.round);
                }
            }
            if letters {
                let ink = brush(color(text_ink(&s)))?;
                if s.outline && !s.filled {
                    rt.SetTextRenderingParams(&self.exact);
                    rt.DrawTextLayout(vec2(at), &l, &ink, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT | D2D1_DRAW_TEXT_OPTIONS_NO_SNAP);
                    rt.SetTextRenderingParams(None);
                } else {
                    rt.DrawTextLayout(vec2(at), &l, &ink, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
                }
            }
        }
        Ok(())
    }

    /// Selection frame, handles and crop shade. These never reach an exported file.
    unsafe fn extras(&self, rt: &ID2D1RenderTarget, doc: &Content, (iw, ih): (f32, f32), v: &View, ex: &Extras<'_>, ms: u32) -> Result<()> {
        let u = ex.ui_scale / v.zoom; // one interface pixel in image units
        let c = |r: f32, g: f32, b: f32, a: f32| D2D1_COLOR_F { r, g, b, a };
        unsafe {
            let white = rt.CreateSolidColorBrush(&c(1.0, 1.0, 1.0, 1.0), None)?;
            let accent = rt.CreateSolidColorBrush(&c(0.37, 0.62, 1.0, 1.0), None)?;
            let handle = |p: Pt| {
                let e = D2D1_ELLIPSE { point: vec2(p), radiusX: 5.0 * u, radiusY: 5.0 * u };
                rt.FillEllipse(&e, &white);
                rt.DrawEllipse(&e, &accent, 1.8 * u, None);
            };
            if let Some(k) = doc.crop {
                let shade = rt.CreateSolidColorBrush(&c(0.05, 0.05, 0.07, if ex.cropping { 0.6 } else { 0.78 }), None)?;
                // Without smoothing, so the four parts meet without a visible seam.
                rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
                for r in [
                    RectF::new(0.0, 0.0, iw, k.y),
                    RectF::new(0.0, k.bottom(), iw, ih - k.bottom()),
                    RectF::new(0.0, k.y, k.x, k.h),
                    RectF::new(k.right(), k.y, iw - k.right(), k.h),
                ] {
                    if r.w > 0.0 && r.h > 0.0 {
                        rt.FillRectangle(&d2d_rect(&r), &shade);
                    }
                }
                rt.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                if ex.cropping {
                    rt.DrawRectangle(&d2d_rect(&k), &white, 1.5 * u, None);
                    let thin = rt.CreateSolidColorBrush(&c(1.0, 1.0, 1.0, 0.35), None)?;
                    for t in [1.0 / 3.0, 2.0 / 3.0] {
                        rt.DrawLine(vec2((k.x + k.w * t, k.y)), vec2((k.x + k.w * t, k.bottom())), &thin, u, None);
                        rt.DrawLine(vec2((k.x, k.y + k.h * t)), vec2((k.right(), k.y + k.h * t)), &thin, u, None);
                    }
                    rect_handles(&k).into_iter().for_each(handle);
                }
            }
            if let Some(i) = doc.items.iter().find(|i| Some(i.id) == ex.selected) {
                if !matches!(i.shape, Shape::Line { .. }) {
                    let mut b = i.bounds();
                    if let Some((_, text)) = ex.typing.filter(|t| t.0 == i.id) {
                        let (w, h) = self.measure(text, i.style.size);
                        // Wide enough to be noticed while it is still empty.
                        (b.w, b.h) = (w.max(48.0 * u), h);
                    }
                    let g = match i.shape {
                        Shape::Box(_) | Shape::Ellipse(_) if !i.style.filled => i.style.size / 2.0 + 3.0 * u,
                        Shape::Pen(_) => i.style.size / 2.0 + 4.0 * u,
                        Shape::Marker(_) => marker_width(i.style.size) / 2.0 + 4.0 * u,
                        Shape::Hide { .. } => 0.0,
                        _ => 5.0 * u,
                    };
                    let faint = rt.CreateSolidColorBrush(&c(0.37, 0.62, 1.0, if i.visible_at(ms) { 0.9 } else { 0.35 }), None)?;
                    rt.DrawRectangle(&d2d_rect(&RectF::new(b.x - g, b.y - g, b.w + 2.0 * g, b.h + 2.0 * g)), &faint, 1.2 * u, None);
                }
                i.handles().into_iter().for_each(handle);
            }
        }
        Ok(())
    }

    unsafe fn path(&self, p: &[Pt], closed: bool) -> Result<ID2D1PathGeometry1> {
        unsafe {
            let g = self.d2d.CreatePathGeometry()?;
            let sink = g.Open()?;
            if let Some(first) = p.first() {
                sink.BeginFigure(vec2(*first), if closed { D2D1_FIGURE_BEGIN_FILLED } else { D2D1_FIGURE_BEGIN_HOLLOW });
                if p.len() == 1 {
                    // A dot still needs some length to get its round caps.
                    sink.AddLine(vec2((first.0 + 0.01, first.1)));
                }
                for q in &p[1..] {
                    sink.AddLine(vec2(*q));
                }
                sink.EndFigure(if closed { D2D1_FIGURE_END_CLOSED } else { D2D1_FIGURE_END_OPEN });
            }
            sink.Close()?;
            Ok(g)
        }
    }
}

fn vec2(p: Pt) -> Vector2 {
    Vector2 { X: p.0, Y: p.1 }
}

fn d2d_rect(r: &RectF) -> D2D_RECT_F {
    D2D_RECT_F { left: r.x, top: r.y, right: r.right(), bottom: r.bottom() }
}

/// Grows to whole pixels inside the picture, so hidden content cannot shine through a soft edge.
fn whole(r: &RectF, base: &Image8) -> RectF {
    let a = (r.x.floor(), r.y.floor());
    let b = (r.right().ceil(), r.bottom().ceil());
    RectF::from_points(a, b).clip(base.w as f32, base.h as f32)
}

fn contrast(c: [u8; 3]) -> [u8; 3] {
    let l = c[0] as f32 * 0.299 + c[1] as f32 * 0.587 + c[2] as f32 * 0.114;
    [if l > 150.0 { 15 } else { 255 }; 3]
}

/// The color of the letters themselves.
pub fn text_ink(s: &Style) -> [u8; 3] {
    if s.filled { contrast(s.color) } else { s.color }
}

fn color(c: [u8; 3]) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: c[0] as f32 / 255.0, g: c[1] as f32 / 255.0, b: c[2] as f32 / 255.0, a: 1.0 }
}

/// Rounds off mouse jitter with quadratic midpoints.
fn smooth(p: &[Pt]) -> Vec<Pt> {
    if p.len() < 3 {
        return p.to_vec();
    }
    let mid = |a: Pt, b: Pt| ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0);
    let mut out = vec![p[0]];
    for w in p.windows(3) {
        let (a, b, c) = (mid(w[0], w[1]), w[1], mid(w[1], w[2]));
        for k in 0..4 {
            let t = k as f32 / 4.0;
            let q = |a: f32, b: f32, c: f32| (1.0 - t) * (1.0 - t) * a + 2.0 * t * (1.0 - t) * b + t * t * c;
            out.push((q(a.0, b.0, c.0), q(a.1, b.1, c.1)));
        }
    }
    out.push(p[p.len() - 1]);
    out
}

fn pixelate(src: &Image8, size: f32) -> Image8 {
    let cell = (size * 2.5 + 6.0).round() as u32;
    let small = src.resized(src.w.div_ceil(cell), src.h.div_ceil(cell));
    let mut out = Image8::new(src.w, src.h);
    for y in 0..src.h {
        for x in 0..src.w {
            let p = small.pixel((x / cell).min(small.w - 1), (y / cell).min(small.h - 1));
            let i = (y as usize * src.w as usize + x as usize) * 4;
            out.px[i..i + 4].copy_from_slice(&p);
        }
    }
    out
}

/// Three box blurs in each direction come very close to a Gaussian.
fn blur(mut img: Image8, size: f32) -> Image8 {
    let r = (size * 1.8 + 4.0).round() as usize;
    let (w, h) = (img.w as usize, img.h as usize);
    let mut tmp = vec![0u8; img.px.len()];
    let pass = |src: &[u8], dst: &mut [u8], n: usize, step: usize, lines: usize, line_step: usize| {
        for l in 0..lines {
            for c in 0..4 {
                let at = |i: isize| src[l * line_step + i.clamp(0, n as isize - 1) as usize * step + c] as u32;
                let mut sum: u32 = (-(r as isize)..=r as isize).map(at).sum();
                let d = 2 * r as u32 + 1;
                for i in 0..n {
                    dst[l * line_step + i * step + c] = ((sum + d / 2) / d) as u8;
                    sum = sum + at(i as isize + r as isize + 1) - at(i as isize - r as isize);
                }
            }
        }
    };
    for _ in 0..3 {
        pass(&img.px, &mut tmp, w, 4, h, w * 4);
        pass(&tmp, &mut img.px, h, w * 4, w, 4);
    }
    img
}


#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Image8 {
        let px = (0..200u32).flat_map(|y| (0..300u32).flat_map(move |x| if (x / 3 + y / 3) % 2 == 0 { [250, 250, 250, 255] } else { [10, 10, 10, 255] })).collect();
        Image8::from_px(300, 200, px)
    }

    fn item(shape: Shape, size: f32) -> Item {
        Item { id: 1, shape, style: Style { color: [255, 0, 0], size, filled: false, outline: false }, time: None }
    }

    #[test]
    fn export_without_edits_is_identical() {
        let r = Renderer::new().unwrap();
        let b = base();
        assert_eq!(r.export(&b, 1, &Content::default(), (300.0, 200.0), 0).unwrap(), b);
        let c = Content { crop: Some(RectF::new(31.0, 17.0, 100.0, 50.0)), ..Default::default() };
        assert_eq!(r.export(&b, 1, &c, (300.0, 200.0), 0).unwrap(), b.crop(31, 17, 100, 50));
    }

    #[test]
    fn hidden_areas_really_hide() {
        let r = Renderer::new().unwrap();
        let b = base();
        for mode in [Hide::Blur, Hide::Pixelate, Hide::Solid] {
            let c = Content { items: vec![item(Shape::Hide { rect: RectF::new(50.4, 40.6, 120.0, 80.0), mode }, 4.0)], ..Default::default() };
            let out = r.export(&b, 1, &c, (300.0, 200.0), 0).unwrap();
            // The black and white pattern must be gone, right up to the edge, and untouched outside.
            for y in 42..118 {
                for x in 52..168 {
                    let v = out.pixel(x, y)[1];
                    assert!(mode == Hide::Solid || (70..190).contains(&v), "{mode:?} at {x},{y}: {v}");
                }
            }
            assert_eq!(out.pixel(48, 60), b.pixel(48, 60));
            assert_eq!(out.pixel(173, 60), b.pixel(173, 60));
        }
    }

    #[test]
    fn text_has_size_and_shows() {
        let r = Renderer::new().unwrap();
        let (w, h) = r.measure("Hello", 5.0);
        assert!(w > 40.0 && h > 25.0);
        let b = Image8::from_px(300, 200, [255u8; 4].repeat(60000));
        let c = Content { items: vec![item(Shape::Text { at: (20.0, 20.0), text: "Hello".into(), size: (w, h) }, 5.0)], ..Default::default() };
        let out = r.export(&b, 1, &c, (300.0, 200.0), 0).unwrap();
        let red = out.px.chunks_exact(4).filter(|p| p[0] > 200 && p[1] < 60).count();
        assert!(red > 100, "{red}");
    }

    #[test]
    fn outline_surrounds_every_letter_and_is_optional() {
        let r = Renderer::new().unwrap();
        let b = Image8::from_px(700, 200, [0u8, 0, 0, 255].repeat(140_000));
        let draw = |outline: bool, text: &str| {
            let (w, h) = r.measure(text, 20.0);
            let mut i = item(Shape::Text { at: (20.0, 20.0), text: text.into(), size: (w, h) }, 20.0);
            i.style.outline = outline;
            r.export(&b, 1, &Content { items: vec![i], ..Default::default() }, (700.0, 200.0), 0).unwrap()
        };
        let red = |p: [u8; 4]| p[0] > 240 && p[1] < 20;
        let white = |p: [u8; 4]| p[1] > 240;
        let black = |p: [u8; 4]| p[0] < 15;
        let count = |i: &Image8, f: &dyn Fn([u8; 4]) -> bool| i.px.chunks_exact(4).filter(|p| f([p[0], p[1], p[2], p[3]])).count();
        // Accents and a second line are separate parts of the shape.
        for text in ["Testing 85%", "\u{c4}\u{e9}j\nq"] {
            let (with, without) = (draw(true, text), draw(false, text));
            assert_eq!(count(&without, &white), 0, "no outline unless asked for");
            assert!(count(&with, &white) > 1000);
            // The letters keep their thickness.
            let (a, b) = (count(&with, &red) as f32, count(&without, &red) as f32);
            assert!((a / b - 1.0).abs() < 0.03, "{a} {b}");
            for y in 2..198 {
                for x in 2..698 {
                    if red(with.pixel(x, y)) {
                        for (nx, ny) in [(x - 2, y), (x + 2, y), (x, y - 2), (x, y + 2)] {
                            assert!(!black(with.pixel(nx, ny)), "gap in the outline at {nx},{ny}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn timed_items_follow_the_clock() {
        let r = Renderer::new().unwrap();
        let b = base();
        let mut i = item(Shape::Box(RectF::new(20.0, 20.0, 50.0, 50.0)), 4.0);
        i.time = Some((500, 1000));
        let c = Content { items: vec![i], ..Default::default() };
        assert_eq!(r.export(&b, 1, &c, (300.0, 200.0), 100).unwrap(), b);
        assert_ne!(r.export(&b, 1, &c, (300.0, 200.0), 700).unwrap(), b);
    }
}
