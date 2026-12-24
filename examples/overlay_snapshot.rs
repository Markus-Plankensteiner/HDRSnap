//! Renders the overlay on a made-up desktop into PNG files, without showing or capturing anything.

use anyhow::{Context, Result};
use hdrsnap::{capture::*, geom::RectI, overlay::*, tonemap::*};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;

fn half(v: f32) -> u16 {
    let (mut lo, mut hi) = (0u16, 0x7bff);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if half_to_f32(mid) < v { lo = mid + 1 } else { hi = mid }
    }
    lo
}

fn main() -> Result<()> {
    let out = std::path::PathBuf::from(std::env::args().nth(1).context("usage: overlay_snapshot <folder>")?);
    std::fs::create_dir_all(&out)?;
    init_process();
    init_thread();
    let cap = Capturer::new();
    let gpu = cap.monitors()?[0].gpu.clone();
    let (w, h) = (1920u32, 1080u32);
    let white = 2.5;
    let px: Vec<u16> = (0..h)
        .flat_map(|y| {
            (0..w).flat_map(move |x| {
                let in_a = (200..900).contains(&x) && (250..800).contains(&y);
                let in_b = (1000..1700).contains(&x) && (400..950).contains(&y);
                let c: [f32; 3] = if in_a {
                    if y < 290 { [0.80, 0.82, 0.86] } else if (y / 24) % 2 == 0 && x > 230 && x < 700 { [0.15; 3] } else { [0.97; 3] }
                } else if in_b {
                    let (dx, dy) = (x as f32 - 1350.0, y as f32 - 650.0);
                    let d = (dx * dx + dy * dy).sqrt();
                    if d < 120.0 { [1.0 + (120.0 - d) / 40.0, 0.9 + (120.0 - d) / 50.0, 0.5] } else { [0.2, 0.3 + y as f32 / 4000.0, 0.55] }
                } else {
                    [0.16 + x as f32 / 9000.0, 0.22 + y as f32 / 6000.0, 0.38]
                };
                let l = |v: f32| half(if v > 1.0 { v * white } else { srgb_decode((v * 255.0) as u8) * white });
                [l(c[0]), l(c[1]), l(c[2]), half(1.0)]
            })
        })
        .collect();
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32, ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA { pSysMem: px.as_ptr() as *const _, SysMemPitch: w * 8, SysMemSlicePitch: 0 };
    let mut tex = None;
    unsafe { gpu.device.CreateTexture2D(&desc, Some(&data), Some(&mut tex))? };
    let frame = Frame { gpu, tex: tex.context("texture")?, w, h, format: RawFormat::ScRgb16F, white, max_nits: 800.0 };
    let mut st = State {
        media: Media::Image, pick: Pick::Area, cursor: (560, 500), drag_from: None, hover: Some(Button::Window), bar_monitor: 0,
        monitors: vec![RectI::new(0, 0, w as i32, h as i32)],
        windows: vec![WinInfo { hwnd: 1, rect: RectI::new(200, 250, 900, 800) }, WinInfo { hwnd: 2, rect: RectI::new(1000, 400, 1700, 950) }],
        last: Some(RectI::new(0, 0, 100, 100)),
        magnify: true,
    };
    let sw = |st: &State| -> Result<[u8; 4]> {
        let (x, y) = st.cursor;
        Ok(ToneMapper::single_pixel(white, &frame.read(RectI::new(x, y, x + 1, y + 1))?))
    };
    render_offscreen(&frame, &st, 0, 1.0, Some(sw(&st)?))?.save_png(&out.join("overlay_hover.png"))?;
    st.drag_from = Some((1080, 480));
    st.cursor = (1600, 860);
    st.media = Media::Gif;
    render_offscreen(&frame, &st, 0, 1.5, Some(sw(&st)?))?.save_png(&out.join("overlay_drag_gif.png"))?;
    st.magnify = false;
    render_offscreen(&frame, &st, 0, 1.5, None)?.save_png(&out.join("overlay_no_magnifier.png"))?;
    st.drag_from = None;
    st.cursor = (560, 500);
    st.media = Media::Text;
    render_offscreen(&frame, &st, 0, 1.0, None)?.save_png(&out.join("overlay_text.png"))?;
    Ok(())
}
