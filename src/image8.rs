//! 8-bit sRGB image used everywhere after tone mapping. RGBA, premultiplied alpha.

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use std::path::Path;

#[derive(Clone, Debug, PartialEq)]
pub struct Image8 {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

/// Writes next to the target and swaps, so a full disk never destroys an existing picture.
pub fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("part");
    let r = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r.with_context(|| format!("could not write {}", path.display()))
}

impl Image8 {
    pub fn new(w: u32, h: u32) -> Self {
        Self { w, h, px: vec![0; w as usize * h as usize * 4] }
    }

    pub fn from_px(w: u32, h: u32, px: Vec<u8>) -> Self {
        assert_eq!(px.len(), w as usize * h as usize * 4);
        Self { w, h, px }
    }

    pub fn is_opaque(&self) -> bool {
        self.px.chunks_exact(4).all(|p| p[3] == 255)
    }

    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * self.w as usize + x as usize) * 4;
        [self.px[i], self.px[i + 1], self.px[i + 2], self.px[i + 3]]
    }

    /// Copies `src` into self with its top left corner at (x, y), clipped.
    pub fn blit(&mut self, src: &Image8, x: i32, y: i32) {
        let x0 = x.max(0);
        let x1 = (x + src.w as i32).min(self.w as i32);
        if x1 <= x0 {
            return;
        }
        for sy in 0..src.h as i32 {
            let dy = y + sy;
            if dy < 0 || dy >= self.h as i32 {
                continue;
            }
            let n = (x1 - x0) as usize * 4;
            let s = (sy as usize * src.w as usize + (x0 - x) as usize) * 4;
            let d = (dy as usize * self.w as usize + x0 as usize) * 4;
            self.px[d..d + n].copy_from_slice(&src.px[s..s + n]);
        }
    }

    pub fn crop(&self, x: i32, y: i32, w: u32, h: u32) -> Image8 {
        let mut out = Image8::new(w, h);
        out.blit(self, -x, -y);
        out
    }

    /// Area-average downscale (or nearest neighbour when enlarging).
    pub fn resized(&self, nw: u32, nh: u32) -> Image8 {
        let (nw, nh) = (nw.max(1), nh.max(1));
        if (nw, nh) == (self.w, self.h) {
            return self.clone();
        }
        let mut out = Image8::new(nw, nh);
        let (sw, sh) = (self.w as u64, self.h as u64);
        out.px.par_chunks_mut(nw as usize * 4).enumerate().for_each(|(y, line)| {
            let y = y as u64;
            let y0 = y * sh / nh as u64;
            let y1 = (((y + 1) * sh).div_ceil(nh as u64)).clamp(y0 + 1, sh);
            for (x, dst) in line.chunks_exact_mut(4).enumerate() {
                let x = x as u64;
                let x0 = x * sw / nw as u64;
                let x1 = (((x + 1) * sw).div_ceil(nw as u64)).clamp(x0 + 1, sw);
                let mut sum = [0u32; 4];
                for sy in y0..y1 {
                    let row = (sy * sw) as usize * 4;
                    for p in self.px[row + x0 as usize * 4..row + x1 as usize * 4].chunks_exact(4) {
                        for c in 0..4 {
                            sum[c] += p[c] as u32;
                        }
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)) as u32;
                for c in 0..4 {
                    dst[c] = ((sum[c] + n / 2) / n) as u8;
                }
            }
        });
        out
    }

    /// Largest size that fits in (mw, mh) with the same aspect ratio, never enlarged.
    pub fn fit(&self, mw: u32, mh: u32) -> (u32, u32) {
        let s = (mw as f64 / self.w as f64).min(mh as f64 / self.h as f64).min(1.0);
        (((self.w as f64 * s).round() as u32).max(1), ((self.h as f64 * s).round() as u32).max(1))
    }

    pub fn encode_png(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let opaque = self.is_opaque();
        {
            let mut enc = png::Encoder::new(&mut out, self.w, self.h);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
            enc.set_compression(png::Compression::Fast);
            enc.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
            let mut wr = enc.write_header()?;
            let data: Vec<u8> = if opaque {
                self.px.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect()
            } else {
                self.px
                    .chunks_exact(4)
                    .flat_map(|p| {
                        let a = p[3] as u32;
                        let un = |c: u8| if a == 0 { 0 } else { ((c as u32 * 255 + a / 2) / a).min(255) as u8 };
                        [un(p[0]), un(p[1]), un(p[2]), p[3]]
                    })
                    .collect()
            };
            wr.write_image_data(&data)?;
            wr.finish()?;
        }
        Ok(out)
    }

    pub fn save_png(&self, path: &Path) -> Result<()> {
        write_file(path, &self.encode_png()?)
    }

    pub fn load_png(path: &Path) -> Result<Image8> {
        let file = std::fs::File::open(path).with_context(|| format!("could not open {}", path.display()))?;
        let mut dec = png::Decoder::new(std::io::BufReader::new(file));
        dec.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
        let mut rd = dec.read_info()?;
        let mut buf = vec![0; rd.output_buffer_size().context("image too large")?];
        let info = rd.next_frame(&mut buf)?;
        buf.truncate(info.buffer_size());
        let mul = |c: u8, a: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
        let px: Vec<u8> = match info.color_type {
            png::ColorType::Rgba => {
                buf.chunks_exact(4).flat_map(|p| [mul(p[0], p[3]), mul(p[1], p[3]), mul(p[2], p[3]), p[3]]).collect()
            }
            png::ColorType::GrayscaleAlpha => {
                buf.chunks_exact(2).flat_map(|p| [mul(p[0], p[1]), mul(p[0], p[1]), mul(p[0], p[1]), p[1]]).collect()
            }
            png::ColorType::Rgb => buf.chunks_exact(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
            png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
            other => bail!("unsupported PNG colour type {other:?}"),
        };
        Ok(Image8::from_px(info.width, info.height, px))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(w: u32, h: u32) -> Image8 {
        let px = (0..h).flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, (x ^ y) as u8, 255])).collect();
        Image8::from_px(w, h, px)
    }

    #[test]
    fn png_round_trip_is_lossless() {
        let img = gradient(97, 53);
        let p = std::env::temp_dir().join(format!("hdrsnap_png_{}.png", std::process::id()));
        img.save_png(&p).unwrap();
        let back = Image8::load_png(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!(img, back);
    }

    #[test]
    fn crop_and_blit_clip_at_edges() {
        let img = gradient(20, 20);
        let c = img.crop(15, 15, 10, 10);
        assert_eq!(c.pixel(0, 0), img.pixel(15, 15));
        assert_eq!(c.pixel(9, 9), [0, 0, 0, 0]);
    }

    #[test]
    fn resize_keeps_flat_colour() {
        let img = Image8::from_px(33, 17, [10, 20, 30, 255].repeat(33 * 17));
        assert!(img.resized(7, 5).px.chunks_exact(4).all(|p| p == [10, 20, 30, 255]));
    }
}
