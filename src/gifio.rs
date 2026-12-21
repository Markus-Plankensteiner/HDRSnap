//! GIF writing and reading.

use crate::frames::Frames;
use crate::image8::Image8;
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::borrow::Cow;
use std::io::Write;
use std::path::Path;

/// One frame ready to encode. `delay_ms` is on the output timeline.
pub struct OutFrame {
    pub img: Image8,
    pub delay_ms: f64,
}

struct Prepared {
    frame: gif::Frame<'static>,
}

/// Palette index reserved for "same as before".
const CLEAR: u8 = 255;

/// Encodes one frame relative to the one before it. Unchanged pixels become transparent, which keeps still
/// areas perfectly stable (no dithering noise) and the file small.
fn prepare(prev: Option<&Image8>, cur: &Image8) -> Result<Option<Prepared>> {
    let (w, h) = (cur.w as usize, cur.h as usize);
    let changed = |i: usize| prev.is_none_or(|p| p.px[i * 4..i * 4 + 3] != cur.px[i * 4..i * 4 + 3]);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if changed(y * w + x) {
                x0 = x0.min(x);
                x1 = x1.max(x + 1);
                y0 = y0.min(y);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x0 >= x1 {
        return Ok(None);
    }
    let (fw, fh) = (x1 - x0, y1 - y0);
    let mut rgba = vec![0u8; fw * fh * 4];
    let mut mask = vec![false; fw * fh];
    for y in 0..fh {
        for x in 0..fw {
            let i = (y + y0) * w + x + x0;
            let o = y * fw + x;
            if changed(i) {
                mask[o] = true;
                rgba[o * 4..o * 4 + 3].copy_from_slice(&cur.px[i * 4..i * 4 + 3]);
                rgba[o * 4 + 3] = 255;
            }
        }
    }
    // The palette is built from changed pixels only.
    let solid: Vec<u8> = rgba.chunks_exact(4).zip(&mask).filter(|(_, m)| **m).flat_map(|(p, _)| [p[0], p[1], p[2], 255]).collect();
    let n = solid.len() / 4;
    let (palette, indexes) = match exact_palette(&rgba, &mask) {
        Some(x) => x,
        None => {
            let mut opt = quantizr::Options::default();
            opt.set_max_colors(255).map_err(|e| anyhow::anyhow!("palette: {e:?}"))?;
            let img = quantizr::Image::new(&solid, n, 1).map_err(|e| anyhow::anyhow!("palette: {e:?}"))?;
            let res = quantizr::QuantizeResult::quantize(&img, &opt);
            let pal: Vec<[u8; 3]> =
                res.get_palette().entries[..res.get_palette().count as usize].iter().map(|c| [c.r, c.g, c.b]).collect();
            let idx = dither(&rgba, &mask, fw, fh, &pal);
            (pal, idx)
        }
    };
    let mut flat: Vec<u8> = palette.iter().flatten().copied().collect();
    flat.resize(256 * 3, 0);
    let mut frame = gif::Frame {
        left: x0 as u16,
        top: y0 as u16,
        width: fw as u16,
        height: fh as u16,
        palette: Some(flat),
        transparent: mask.iter().any(|m| !m).then_some(CLEAR),
        dispose: gif::DisposalMethod::Keep,
        buffer: Cow::Owned(indexes),
        ..Default::default()
    };
    frame.make_lzw_pre_encoded();
    Ok(Some(Prepared { frame }))
}

/// Lossless when a frame has at most 255 new colours, which is common for user interfaces.
fn exact_palette(rgba: &[u8], mask: &[bool]) -> Option<(Vec<[u8; 3]>, Vec<u8>)> {
    let mut map = std::collections::HashMap::<[u8; 3], u8>::new();
    let mut pal = Vec::new();
    let mut idx = vec![CLEAR; mask.len()];
    for (i, p) in rgba.chunks_exact(4).enumerate().filter(|(i, _)| mask[*i]) {
        let c = [p[0], p[1], p[2]];
        idx[i] = match map.get(&c) {
            Some(&k) => k,
            None => {
                if pal.len() == 255 {
                    return None;
                }
                pal.push(c);
                map.insert(c, pal.len() as u8 - 1);
                pal.len() as u8 - 1
            }
        };
    }
    Some((pal, idx))
}

/// Error diffusion that never crosses into unchanged pixels and is damped to avoid worm patterns.
fn dither(rgba: &[u8], mask: &[bool], w: usize, h: usize, pal: &[[u8; 3]]) -> Vec<u8> {
    let near = Nearest::new(pal);
    let mut idx = vec![CLEAR; w * h];
    let mut cur = vec![[0f32; 3]; w + 2];
    let mut next = vec![[0f32; 3]; w + 2];
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            if !mask[i] {
                continue;
            }
            let e = cur[x + 1];
            let want: [f32; 3] = std::array::from_fn(|c| (rgba[i * 4 + c] as f32 + e[c].clamp(-24.0, 24.0)).clamp(0.0, 255.0));
            let k = near.find(want.map(|v| (v + 0.5) as u8));
            idx[i] = k;
            for c in 0..3 {
                let err = (want[c] - pal[k as usize][c] as f32) * 0.85;
                cur[x + 2][c] += err * 7.0 / 16.0;
                next[x][c] += err * 3.0 / 16.0;
                next[x + 1][c] += err * 5.0 / 16.0;
                next[x + 2][c] += err * 1.0 / 16.0;
            }
        }
        std::mem::swap(&mut cur, &mut next);
        next.iter_mut().for_each(|e| *e = [0.0; 3]);
    }
    idx
}

/// Nearest palette colour with a per-colour memo, since screens reuse few colours.
struct Nearest<'a> {
    pal: &'a [[u8; 3]],
    memo: std::cell::RefCell<Vec<u32>>,
}

impl<'a> Nearest<'a> {
    fn new(pal: &'a [[u8; 3]]) -> Self {
        Self { pal, memo: std::cell::RefCell::new(vec![u32::MAX; 1 << 14]) }
    }

    fn find(&self, c: [u8; 3]) -> u8 {
        let key = (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32;
        let slot = (key.wrapping_mul(0x9E37_79B1) >> 18) as usize;
        let mut memo = self.memo.borrow_mut();
        // 24 bits of colour cannot collide with the "empty" marker because the index is below 255.
        if memo[slot] != u32::MAX && memo[slot] >> 8 == key {
            return memo[slot] as u8;
        }
        let mut best = (u32::MAX, 0u8);
        for (i, p) in self.pal.iter().enumerate() {
            let d = |k: usize| (c[k] as i32 - p[k] as i32).pow(2) as u32;
            // Rough brightness weighting: the eye notices green most, blue least.
            let dist = d(0) * 3 + d(1) * 6 + d(2) * 2;
            if dist < best.0 {
                best = (dist, i as u8);
            }
        }
        memo[slot] = key << 8 | best.1 as u32;
        best.1
    }
}

/// Encodes `count` frames. `fetch` runs in order on this thread, `finish` (drawing, scaling) in parallel.
/// `progress` returns false to cancel.
pub fn encode<T: Send>(
    out: impl Write,
    (w, h): (u32, u32),
    count: usize,
    mut fetch: impl FnMut(usize) -> T,
    finish: impl Fn(T) -> Result<OutFrame> + Sync,
    mut progress: impl FnMut(f32) -> bool,
) -> Result<()> {
    if count == 0 {
        bail!("there are no frames to save");
    }
    if w == 0 || h == 0 || w > 65_535 || h > 65_535 {
        bail!("GIF size {w} x {h} is not possible");
    }
    let mut enc = gif::Encoder::new(out, w as u16, h as u16, &[])?;
    enc.set_repeat(gif::Repeat::Infinite)?;
    let mut prev: Option<Image8> = None;
    let mut pending: Option<gif::Frame<'static>> = None;
    // GIF time runs in 1/100 s. Round against the running clock so errors do not add up.
    let (mut clock, mut written) = (0.0f64, 0i64);
    let mut close = |f: &mut gif::Frame<'static>, end_ms: f64| {
        let end = (end_ms / 10.0).round() as i64;
        let d = (end - written).max(2);
        written += d;
        f.delay = d.min(65_535) as u16;
    };
    // Frames in work at the same time, fewer for large pictures to keep memory use sensible.
    let chunk = rayon::current_num_threads().clamp(2, 16).min((300_000_000 / (w as usize * h as usize * 4)).max(2));
    let mut i = 0;
    while i < count {
        let n = chunk.min(count - i);
        let raw: Vec<T> = (i..i + n).map(&mut fetch).collect();
        let frames: Vec<OutFrame> = raw.into_par_iter().map(&finish).collect::<Result<_>>()?;
        if let Some(f) = frames.iter().find(|f| (f.img.w, f.img.h) != (w, h)) {
            bail!("frame size {} x {} does not match {w} x {h}", f.img.w, f.img.h);
        }
        let ready: Vec<Result<Option<Prepared>>> = (0..n)
            .into_par_iter()
            .map(|k| prepare(if k == 0 { prev.as_ref() } else { Some(&frames[k - 1].img) }, &frames[k].img))
            .collect();
        for (f, r) in frames.iter().zip(ready) {
            if let Some(p) = r? {
                if let Some(mut done) = pending.replace(p.frame) {
                    close(&mut done, clock);
                    enc.write_lzw_pre_encoded_frame(&done)?;
                }
            }
            clock += f.delay_ms;
        }
        prev = frames.into_iter().next_back().map(|f| f.img);
        i += n;
        if !progress(i as f32 / count as f32) {
            bail!("cancelled");
        }
    }
    if let Some(mut last) = pending {
        close(&mut last, clock);
        enc.write_lzw_pre_encoded_frame(&last)?;
    }
    // Explicitly, because errors while closing would otherwise go unnoticed (a full disk, for example).
    enc.into_inner()?.flush()?;
    Ok(())
}

/// Just the first picture, for thumbnails.
pub fn first_frame(path: &Path) -> Result<Image8> {
    Ok(load_some(path, 1)?.get(0))
}

/// Loads any GIF into the recording format so it can be edited.
pub fn load(path: &Path) -> Result<Frames> {
    load_some(path, usize::MAX)
}

fn load_some(path: &Path, max: usize) -> Result<Frames> {
    let file = std::fs::File::open(path).with_context(|| format!("could not open {}", path.display()))?;
    let mut opt = gif::DecodeOptions::new();
    opt.set_color_output(gif::ColorOutput::RGBA);
    // The default of 50 MB is too small for recordings of 5K screens.
    opt.set_memory_limit(gif::MemoryLimit::Bytes(600_000_000.try_into().unwrap()));
    let mut dec = opt.read_info(std::io::BufReader::new(file))?;
    let (w, h) = (dec.width() as u32, dec.height() as u32);
    if w as u64 * h as u64 > 150_000_000 {
        bail!("the GIF is too large");
    }
    let mut canvas = Image8::from_px(w, h, [255u8; 4].repeat((w * h) as usize));
    let mut out = Frames::new(w, h);
    while out.len() < max
        && let Some(f) = dec.read_next_frame()?
    {
        let before = (f.dispose == gif::DisposalMethod::Previous).then(|| canvas.clone());
        let area = (f.left as usize, f.top as usize, f.width as usize, f.height as usize);
        for y in 0..area.3.min((h as usize).saturating_sub(area.1)) {
            for x in 0..area.2.min((w as usize).saturating_sub(area.0)) {
                let s = (y * area.2 + x) * 4;
                if f.buffer[s + 3] > 0 {
                    let d = ((y + area.1) * w as usize + x + area.0) * 4;
                    canvas.px[d..d + 3].copy_from_slice(&f.buffer[s..s + 3]);
                }
            }
        }
        // Browsers treat very short delays as 100 ms.
        let ms = if f.delay < 2 { 100 } else { f.delay as u32 * 10 };
        out.push(&canvas, ms);
        match f.dispose {
            gif::DisposalMethod::Background => {
                for y in area.1..(area.1 + area.3).min(h as usize) {
                    let a = (y * w as usize + area.0) * 4;
                    let b = (y * w as usize + (area.0 + area.2).min(w as usize)) * 4;
                    canvas.px[a..b.max(a)].fill(255);
                }
            }
            gif::DisposalMethod::Previous => canvas = before.unwrap(),
            _ => {}
        }
    }
    if out.is_empty() { bail!("the GIF contains no frames") } else { Ok(out) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(frames: &[(Image8, f64)]) -> Vec<u8> {
        let mut v = Vec::new();
        let (w, h) = (frames[0].0.w, frames[0].0.h);
        encode(&mut v, (w, h), frames.len(), |i| OutFrame { img: frames[i].0.clone(), delay_ms: frames[i].1 }, Ok, |_| true).unwrap();
        v
    }

    fn read(v: &[u8]) -> Frames {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("hdrsnap_gif_{}_{n}.gif", std::process::id()));
        std::fs::write(&p, v).unwrap();
        let f = load(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        f
    }

    fn ui_frame(i: usize) -> Image8 {
        let mut f = Image8::from_px(120, 80, [240, 240, 245, 255].repeat(9600));
        let block = Image8::from_px(20, 10, [30, 90 + i as u8, 200, 255].repeat(200));
        f.blit(&block, i as i32 * 3, 20 + i as i32);
        f
    }

    #[test]
    fn interface_recordings_are_lossless() {
        let src: Vec<_> = (0..40).map(|i| (ui_frame(i), 50.0)).collect();
        let back = read(&write(&src));
        assert_eq!(back.len(), 40);
        for i in 0..40 {
            assert_eq!(back.get(i), src[i].0, "frame {i}");
        }
        assert_eq!(back.duration_ms(), 2000);
    }

    #[test]
    fn photo_content_stays_close_and_still_parts_do_not_flicker() {
        let photo = |shift: u32| {
            let px = (0..100u32)
                .flat_map(|y| {
                    (0..160u32).flat_map(move |x| {
                        let s = if x >= 80 { shift * 9 } else { 0 };
                        [(x * 255 / 160) as u8, (y * 255 / 100) as u8, ((x + y + s) % 256) as u8, 255]
                    })
                })
                .collect();
            Image8::from_px(160, 100, px)
        };
        let src: Vec<_> = (0..6).map(|i| (photo(i), 40.0)).collect();
        let back = read(&write(&src));
        let first = back.get(0);
        for i in 0..6 {
            let img = back.get(i);
            let err: u64 = img.px.iter().zip(&src[i].0.px).map(|(a, b)| (*a as i64 - *b as i64).unsigned_abs()).sum();
            let mean = err as f64 / (160.0 * 100.0 * 3.0);
            assert!(mean < 9.0, "frame {i} mean error {mean}");
            for y in 0..100 {
                for x in 0..80 {
                    assert_eq!(img.pixel(x, y), first.pixel(x, y), "still area changed");
                }
            }
        }
    }

    #[test]
    fn identical_frames_merge_and_timing_does_not_drift() {
        let a = ui_frame(0);
        let b = ui_frame(5);
        let src: Vec<_> = (0..90).map(|i| (if i / 30 % 2 == 0 { a.clone() } else { b.clone() }, 1000.0 / 30.0)).collect();
        let back = read(&write(&src));
        assert_eq!(back.len(), 3);
        assert_eq!(back.duration_ms(), 3000);
        let odd: Vec<_> = (0..30).map(|i| (ui_frame(i), 33.333)).collect();
        assert_eq!(read(&write(&odd)).duration_ms(), 1000);
    }

    #[test]
    fn can_be_cancelled() {
        let r = encode(Vec::new(), (120, 80), 100, |i| OutFrame { img: ui_frame(i % 30), delay_ms: 50.0 }, Ok, |p| p < 0.3);
        assert!(r.is_err());
    }
}
