//! Screen capture that keeps HDR data: Desktop Duplication first (fast), Windows.Graphics.Capture as fallback.

use crate::geom::RectI;
use crate::tonemap::{RawFormat, RawImage};
use rayon::prelude::*;
use anyhow::{Context, Result, anyhow, bail};
use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::*;
use windows::Win32::UI::HiDpi::*;
use windows::core::*;

/// One graphics adapter and the devices created on it.
pub struct Gpu {
    pub luid: (u32, i32),
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    d2d: OnceCell<ID2D1Device>,
    staging: RefCell<Option<(u32, u32, RawFormat, ID3D11Texture2D)>>,
}

impl Gpu {
    fn new(adapter: &IDXGIAdapter1) -> Result<Rc<Gpu>> {
        let desc = unsafe { adapter.GetDesc1()? };
        let (mut device, mut ctx) = (None, None);
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )?
        };
        Ok(Rc::new(Gpu {
            luid: (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart),
            device: device.context("no D3D11 device")?,
            ctx: ctx.context("no D3D11 context")?,
            d2d: OnceCell::new(),
            staging: RefCell::new(None),
        }))
    }

    pub fn d2d(&self) -> Result<&ID2D1Device> {
        if let Some(d) = self.d2d.get() {
            return Ok(d);
        }
        let dxgi: IDXGIDevice = self.device.cast()?;
        let dev = unsafe {
            let f: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            f.CreateDevice(&dxgi)?
        };
        Ok(self.d2d.get_or_init(|| dev))
    }

    /// Frees memory that is only useful while capturing.
    pub fn trim(&self) {
        *self.staging.borrow_mut() = None;
        unsafe {
            self.ctx.ClearState();
            self.ctx.Flush();
            if let Ok(d) = self.device.cast::<IDXGIDevice3>() {
                d.Trim();
            }
        }
    }

    fn is_lost(&self) -> bool {
        unsafe { self.device.GetDeviceRemovedReason().is_err() }
    }

    pub fn winrt_device(&self) -> Result<IDirect3DDevice> {
        let dxgi: IDXGIDevice = self.device.cast()?;
        Ok(unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi)? }.cast()?)
    }
}

#[derive(Clone)]
pub struct Monitor {
    output: IDXGIOutput6,
    pub handle: HMONITOR,
    pub name: String,
    /// Position on the virtual desktop in physical pixels.
    pub rect: RectI,
    pub dpi: u32,
    pub hdr: bool,
    /// scRGB value of SDR white on this monitor (1.0 = 80 nits).
    pub white: f32,
    pub max_nits: f32,
    rotated: bool,
    pub gpu: Rc<Gpu>,
}

impl Monitor {
    pub fn scale(&self) -> f32 {
        self.dpi as f32 / 96.0
    }
}

/// A frozen frame that lives on the GPU.
pub struct Frame {
    pub gpu: Rc<Gpu>,
    pub tex: ID3D11Texture2D,
    pub w: u32,
    pub h: u32,
    pub format: RawFormat,
    pub white: f32,
    pub max_nits: f32,
}

impl Frame {
    /// Copies part of the frame to main memory. The rectangle is clipped to the frame.
    pub fn read(&self, r: RectI) -> Result<RawImage> {
        let r = r.intersect(&RectI::new(0, 0, self.w as i32, self.h as i32));
        if r.is_empty() {
            bail!("nothing to capture");
        }
        read_texture(&self.gpu, &self.tex, r, self.format)
    }
}

fn dxgi_format(f: RawFormat) -> DXGI_FORMAT {
    match f {
        RawFormat::ScRgb16F => DXGI_FORMAT_R16G16B16A16_FLOAT,
        RawFormat::Bgra8 => DXGI_FORMAT_B8G8R8A8_UNORM,
    }
}

fn texture(gpu: &Gpu, w: u32, h: u32, format: RawFormat, staging: bool) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: dxgi_format(format),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
        BindFlags: if staging { 0 } else { D3D11_BIND_SHADER_RESOURCE.0 as u32 },
        CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
        MiscFlags: 0,
    };
    let mut t = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut t))? };
    t.context("no texture")
}

/// Reads a region of a texture through a staging copy.
pub fn read_texture(gpu: &Gpu, tex: &ID3D11Texture2D, r: RectI, format: RawFormat) -> Result<RawImage> {
    let (w, h) = (r.w() as u32, r.h() as u32);
    let cached = gpu.staging.borrow_mut().take().filter(|s| (s.0, s.1, s.2) == (w, h, format));
    let st = match cached {
        Some(s) => s.3,
        None => texture(gpu, w, h, format, true)?,
    };
    let bx = D3D11_BOX { left: r.l as u32, top: r.t as u32, front: 0, right: r.r as u32, bottom: r.b as u32, back: 1 };
    let bpp = if format == RawFormat::ScRgb16F { 8 } else { 4 };
    let row = w as usize * bpp;
    let mut bytes = vec![0u8; row * h as usize];
    unsafe {
        gpu.ctx.CopySubresourceRegion(&st, 0, 0, 0, 0, tex, 0, Some(&bx));
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
        // Large copies are limited by one core, so several share the work.
        let (base, pitch) = (map.pData as usize, map.RowPitch as usize);
        let rows = (h as usize).div_ceil(32).max(16);
        bytes.par_chunks_mut(row * rows).enumerate().for_each(|(k, part)| {
            for (y, dst) in part.chunks_exact_mut(row).enumerate() {
                let src = (base + (k * rows + y) * pitch) as *const u8;
                std::ptr::copy_nonoverlapping(src, dst.as_mut_ptr(), row);
            }
        });
        gpu.ctx.Unmap(&st, 0);
    }
    *gpu.staging.borrow_mut() = Some((w, h, format, st));
    Ok(RawImage { w, h, format, bytes })
}

fn texture_format(tex: &ID3D11Texture2D) -> Result<(u32, u32, RawFormat)> {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut d) };
    let f = match d.Format {
        DXGI_FORMAT_R16G16B16A16_FLOAT => RawFormat::ScRgb16F,
        DXGI_FORMAT_B8G8R8A8_UNORM => RawFormat::Bgra8,
        other => bail!("unexpected capture format {}", other.0),
    };
    Ok((d.Width, d.Height, f))
}

fn wide_to_string(w: &[u16]) -> String {
    String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())])
}

/// SDR white level per GDI device name, as an scRGB value.
fn sdr_white_levels() -> HashMap<String, f32> {
    let mut out = HashMap::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_err() {
            return out;
        }
        for p in &paths[..np as usize] {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of_val(&src) as u32,
                adapterId: p.sourceInfo.adapterId,
                id: p.sourceInfo.id,
            };
            let mut lvl = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            lvl.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of_val(&lvl) as u32,
                adapterId: p.targetInfo.adapterId,
                id: p.targetInfo.id,
            };
            if DisplayConfigGetDeviceInfo(&mut src.header) == 0
                && DisplayConfigGetDeviceInfo(&mut lvl.header) == 0
                && lvl.SDRWhiteLevel > 0
            {
                out.insert(wide_to_string(&src.viewGdiDeviceName), lvl.SDRWhiteLevel as f32 / 1000.0);
            }
        }
    }
    out
}

pub struct Capturer {
    factory: RefCell<Option<IDXGIFactory1>>,
    gpus: RefCell<Vec<Rc<Gpu>>>,
    /// Monitors where Desktop Duplication delivered an empty frame.
    no_dda: RefCell<HashSet<String>>,
}

impl Capturer {
    pub fn new() -> Self {
        Self { factory: RefCell::new(None), gpus: RefCell::new(Vec::new()), no_dda: RefCell::new(HashSet::new()) }
    }

    fn factory(&self) -> Result<IDXGIFactory1> {
        let mut f = self.factory.borrow_mut();
        if let Some(x) = f.as_ref()
            && unsafe { x.IsCurrent().as_bool() }
        {
            return Ok(x.clone());
        }
        let x: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
        *f = Some(x.clone());
        Ok(x)
    }

    fn gpu(&self, adapter: &IDXGIAdapter1) -> Result<Rc<Gpu>> {
        let d = unsafe { adapter.GetDesc1()? };
        let luid = (d.AdapterLuid.LowPart, d.AdapterLuid.HighPart);
        let mut gpus = self.gpus.borrow_mut();
        gpus.retain(|g| !g.is_lost());
        if let Some(g) = gpus.iter().find(|g| g.luid == luid) {
            return Ok(g.clone());
        }
        let g = Gpu::new(adapter)?;
        gpus.push(g.clone());
        Ok(g)
    }

    pub fn monitors(&self) -> Result<Vec<Monitor>> {
        let factory = self.factory()?;
        let white = sdr_white_levels();
        let mut out = Vec::new();
        let mut ai = 0;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(ai) } {
            ai += 1;
            let mut oi = 0;
            while let Ok(o) = unsafe { adapter.EnumOutputs(oi) } {
                oi += 1;
                let output: IDXGIOutput6 = o.cast()?;
                let d = unsafe { output.GetDesc1()? };
                if !d.AttachedToDesktop.as_bool() {
                    continue;
                }
                let name = wide_to_string(&d.DeviceName);
                let (mut dx, mut dy) = (96, 96);
                unsafe {
                    let _ = GetDpiForMonitor(d.Monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
                }
                let c = d.DesktopCoordinates;
                let hdr = d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                out.push(Monitor {
                    output,
                    handle: d.Monitor,
                    rect: RectI::new(c.left, c.top, c.right, c.bottom),
                    dpi: dx,
                    hdr,
                    white: white.get(&name).copied().unwrap_or(if hdr { 3.0 } else { 1.0 }),
                    max_nits: d.MaxLuminance,
                    rotated: !matches!(d.Rotation, DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED),
                    gpu: self.gpu(&adapter)?,
                    name,
                });
            }
        }
        if out.is_empty() { Err(anyhow!("no active monitor found")) } else { Ok(out) }
    }

    pub fn trim(&self) {
        self.gpus.borrow().iter().for_each(|g| g.trim());
    }

    /// Takes a still of a whole monitor, without the mouse pointer.
    pub fn capture(&self, m: &Monitor) -> Result<Frame> {
        // Duplicated frames of rotated screens arrive unrotated, so let Graphics Capture handle those.
        if !m.rotated && !self.no_dda.borrow().contains(&m.name) {
            match duplicate(m) {
                Ok(Some(f)) => return Ok(f),
                Ok(None) => {
                    self.no_dda.borrow_mut().insert(m.name.clone());
                }
                Err(_) => {}
            }
        }
        let item: GraphicsCaptureItem = unsafe {
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForMonitor(m.handle)?
        };
        grab_item(&m.gpu, &item, m.white, m.max_nits)
    }

    /// Takes a still of one window, including parts hidden behind other windows.
    pub fn capture_window(&self, hwnd: HWND, m: &Monitor) -> Result<Frame> {
        let item: GraphicsCaptureItem = unsafe {
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForWindow(hwnd)?
        };
        grab_item(&m.gpu, &item, m.white, m.max_nits)
    }
}

impl Default for Capturer {
    fn default() -> Self {
        Self::new()
    }
}

/// `Ok(None)` means duplication "worked" but produced an empty image, a known driver problem with HDR.
fn duplicate(m: &Monitor) -> Result<Option<Frame>> {
    let gpu = &m.gpu;
    let dup = unsafe {
        m.output.DuplicateOutput1(&gpu.device, 0, &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM])?
    };
    for _ in 0..4 {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        match unsafe { dup.AcquireNextFrame(60, &mut info, &mut res) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => continue,
            Err(e) => return Err(e.into()),
        }
        if info.LastPresentTime == 0 {
            // Only the pointer moved; there is no picture in this one yet.
            unsafe { dup.ReleaseFrame()? };
            continue;
        }
        let src: ID3D11Texture2D = res.context("no frame")?.cast()?;
        let (w, h, format) = texture_format(&src)?;
        let tex = texture(gpu, w, h, format, false)?;
        unsafe {
            gpu.ctx.CopyResource(&tex, &src);
            dup.ReleaseFrame()?;
        }
        let f = Frame { gpu: gpu.clone(), tex, w, h, format, white: m.white, max_nits: m.max_nits };
        return Ok(if looks_empty(&f)? { None } else { Some(f) });
    }
    bail!("Desktop Duplication delivered no picture")
}

fn looks_empty(f: &Frame) -> Result<bool> {
    for i in 0..8 {
        let y = (f.h as i32 - 1) * i / 7;
        if f.read(RectI::new(0, y, f.w as i32, y + 1))?.bytes.iter().any(|&b| b != 0) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A running Windows.Graphics.Capture session. Closed on drop.
pub struct Session {
    pub pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pub gpu: Rc<Gpu>,
}

impl Session {
    pub fn start(gpu: &Rc<Gpu>, item: &GraphicsCaptureItem, cursor: bool, buffers: i32) -> Result<Session> {
        let dev = gpu.winrt_device()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &dev,
            DirectXPixelFormat::R16G16B16A16Float,
            buffers,
            item.Size()?,
        )?;
        let session = pool.CreateCaptureSession(item)?;
        // Both fail harmlessly on Windows versions that lack them.
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        session.StartCapture()?;
        Ok(Session { pool, session, gpu: gpu.clone() })
    }

    pub fn for_monitor(m: &Monitor, cursor: bool) -> Result<Session> {
        let item: GraphicsCaptureItem = unsafe {
            factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForMonitor(m.handle)?
        };
        Session::start(&m.gpu, &item, cursor, 3)
    }

    /// The newest waiting frame, if any. Keep the returned frame alive while its texture is in use.
    pub fn latest(&self) -> Option<Direct3D11CaptureFrame> {
        let mut newest = None;
        while let Ok(f) = self.pool.TryGetNextFrame() {
            if let Some(old) = newest.replace(f) {
                let _ = Direct3D11CaptureFrame::Close(&old);
            }
        }
        newest
    }

    pub fn texture(f: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
        let acc: IDirect3DDxgiInterfaceAccess = f.Surface()?.cast()?;
        Ok(unsafe { acc.GetInterface()? })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn grab_item(gpu: &Rc<Gpu>, item: &GraphicsCaptureItem, white: f32, max_nits: f32) -> Result<Frame> {
    let s = Session::start(gpu, item, false, 1)?;
    let start = Instant::now();
    let f = loop {
        if let Ok(f) = s.pool.TryGetNextFrame() {
            break f;
        }
        if start.elapsed() > Duration::from_secs(2) {
            bail!("Windows delivered no picture within 2 seconds");
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    let src = Session::texture(&f)?;
    let size = f.ContentSize()?;
    let (tw, th, format) = texture_format(&src)?;
    let (w, h) = ((size.Width.max(1) as u32).min(tw), (size.Height.max(1) as u32).min(th));
    let tex = texture(gpu, w, h, format, false)?;
    let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
    unsafe { gpu.ctx.CopySubresourceRegion(&tex, 0, 0, 0, 0, &src, 0, Some(&bx)) };
    f.Close()?;
    Ok(Frame { gpu: gpu.clone(), tex, w, h, format, white, max_nits })
}

/// Call once per thread that captures, before anything else.
pub fn init_thread() {
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
}

/// Physical pixels everywhere, on every monitor.
pub fn init_process() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}
