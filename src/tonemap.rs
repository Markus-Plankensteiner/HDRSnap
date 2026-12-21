//! Turns captured frames into ordinary 8-bit sRGB.
//!
//! On an HDR desktop Windows composes in scRGB: linear light, 1.0 = 80 nits. Normal (SDR) content sits at
//! the user's "SDR content brightness", so SDR white lands at `white` (for example 2.5 at 200 nits). Dividing
//! by that factor restores exactly the pixel values an app drew. Only light above SDR white is compressed.

use crate::image8::Image8;
use rayon::prelude::*;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawFormat {
    /// 4 x half float, linear scRGB.
    ScRgb16F,
    Bgra8,
}

/// Tightly packed CPU copy of part of a captured frame.
pub struct RawImage {
    pub w: u32,
    pub h: u32,
    pub format: RawFormat,
    pub bytes: Vec<u8>,
}

pub fn half_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let e = ((h >> 10) & 0x1f) as i32;
    let m = (h & 0x3ff) as f32;
    sign * match e {
        0 => m * 2f32.powi(-24),
        31 if m == 0.0 => f32::INFINITY,
        31 => 0.0, // NaN: treat as black
        _ => (1.0 + m / 1024.0) * 2f32.powi(e - 15),
    }
}

fn half_table() -> &'static [f32] {
    static T: OnceLock<Vec<f32>> = OnceLock::new();
    T.get_or_init(|| (0..=u16::MAX).map(half_to_f32).collect())
}

/// Linear light (0..1) to an sRGB byte, using the exact piecewise curve.
pub fn srgb_encode(l: f32) -> u8 {
    let l = l.clamp(0.0, 1.0);
    let v = if l <= 0.003_130_8 { l * 12.92 } else { 1.055 * l.powf(1.0 / 2.4) - 0.055 };
    (v * 255.0 + 0.5) as u8
}

pub fn srgb_decode(v: u8) -> f32 {
    let v = v as f32 / 255.0;
    if v <= 0.040_45 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
}

/// Smooth shoulder. Below `knee` nothing changes; `peak` maps to 1.0. It joins the straight part without a
/// visible edge and turns into "no change" as `peak` approaches 1.
pub fn shoulder(x: f32, knee: f32, peak: f32) -> f32 {
    if x <= knee || peak <= 1.0 {
        return x.min(1.0);
    }
    let u = (x.min(peak) - knee) / (1.0 - knee);
    let top = (peak - knee) / (1.0 - knee);
    knee + (1.0 - knee) * (u * (1.0 + u / (top * top)) / (1.0 + u))
}

/// Light this far above SDR white counts as a highlight. Leaves room for half float rounding.
const HIGHLIGHT: f32 = 1.004;
const BINS: usize = 512;
const MAX_REL: f32 = 128.0;

pub struct ToneMapper {
    white: f32,
    headroom: f32,
    knee: f32,
    /// Half float bits to sRGB byte for the untouched range.
    direct: Vec<u8>,
}

impl ToneMapper {
    /// `white`: scRGB value of SDR white. `max_nits`: display peak. `knee`: where highlight compression starts.
    pub fn new(white: f32, max_nits: f32, knee: f32) -> Self {
        let white = if white.is_finite() && white > 0.05 { white } else { 1.0 };
        let max_nits = if (80.0..=10_000.0).contains(&max_nits) { max_nits } else { 1000.0 };
        let direct = half_table().iter().map(|&v| srgb_encode(v / white)).collect();
        Self { white, headroom: (max_nits / 80.0 / white).max(1.0), knee: knee.clamp(0.1, 0.98), direct }
    }

    /// One pixel without building the full table. Highlights simply clip.
    pub fn single_pixel(white: f32, raw: &RawImage) -> [u8; 4] {
        let b = &raw.bytes;
        match raw.format {
            RawFormat::Bgra8 => [b[2], b[1], b[0], 255],
            RawFormat::ScRgb16F => {
                let c = |i: usize| srgb_encode(half_to_f32(u16::from_le_bytes([b[i], b[i + 1]])) / white);
                [c(0), c(2), c(4), 255]
            }
        }
    }

    /// Brightest meaningful level relative to SDR white, 1.0 when there are no highlights. A handful of stray
    /// pixels is ignored so one sparkle does not darken a whole screenshot.
    pub fn peak(&self, raw: &RawImage) -> f32 {
        if raw.format != RawFormat::ScRgb16F {
            return 1.0;
        }
        let table = half_table();
        let scale = BINS as f32 / MAX_REL.ln();
        let hist = raw
            .bytes
            .par_chunks(raw.w as usize * 8 * 16)
            .map(|rows| {
                let mut h = vec![0u32; BINS];
                for p in rows.chunks_exact(8) {
                    let c = |i: usize| table[u16::from_le_bytes([p[i], p[i + 1]]) as usize];
                    let m = c(0).max(c(2)).max(c(4)) / self.white;
                    if m > HIGHLIGHT {
                        h[((m.ln() * scale) as usize).min(BINS - 1)] += 1;
                    }
                }
                h
            })
            .reduce(
                || vec![0u32; BINS],
                |mut a, b| {
                    a.iter_mut().zip(b).for_each(|(x, y)| *x += y);
                    a
                },
            );
        let ignore = (raw.w as u64 * raw.h as u64) / 20_000;
        let mut seen = 0u64;
        for (i, &n) in hist.iter().enumerate().rev() {
            seen += n as u64;
            if n > 0 && seen > ignore {
                return ((i + 1) as f32 / scale).exp().min(self.headroom).max(1.0);
            }
        }
        1.0
    }

    pub fn map(&self, raw: &RawImage, peak: f32) -> Image8 {
        let mut out = Image8::new(raw.w, raw.h);
        let row = raw.w as usize * 4;
        if row == 0 {
            return out;
        }
        match raw.format {
            RawFormat::Bgra8 => out.px.par_chunks_mut(row).zip(raw.bytes.par_chunks(row)).for_each(|(d, s)| {
                for (d, s) in d.chunks_exact_mut(4).zip(s.chunks_exact(4)) {
                    d.copy_from_slice(&[s[2], s[1], s[0], 255]);
                }
            }),
            RawFormat::ScRgb16F => {
                let table = half_table();
                let limit = if peak > 1.0 { self.knee * self.white } else { f32::INFINITY };
                out.px.par_chunks_mut(row).zip(raw.bytes.par_chunks(row * 2)).for_each(|(d, s)| {
                    for (d, s) in d.chunks_exact_mut(4).zip(s.chunks_exact(8)) {
                        let bits = |i: usize| u16::from_le_bytes([s[i], s[i + 1]]) as usize;
                        let (r, g, b) = (bits(0), bits(2), bits(4));
                        let m = table[r].max(table[g]).max(table[b]);
                        if m <= limit {
                            d.copy_from_slice(&[self.direct[r], self.direct[g], self.direct[b], 255]);
                        } else {
                            // Scale all three channels together so highlights keep their hue.
                            let m = (m / self.white).min(1.0e6);
                            let k = shoulder(m, self.knee, peak) / m;
                            let enc = |i: usize| srgb_encode((table[i] / self.white).min(1.0e6) * k);
                            d.copy_from_slice(&[enc(r), enc(g), enc(b), 255]);
                        }
                    }
                });
            }
        }
        out
    }

    pub fn convert(&self, raw: &RawImage) -> Image8 {
        self.map(raw, self.peak(raw))
    }

    /// Carries over transparency in the four corners of a window capture, so rounded corners stay clean.
    pub fn apply_corner_alpha(&self, raw: &RawImage, img: &mut Image8, radius: u32) {
        if raw.format != RawFormat::ScRgb16F || raw.w < radius * 4 || raw.h < radius * 4 {
            return;
        }
        let table = half_table();
        for y in (0..radius).chain(raw.h - radius..raw.h) {
            for x in (0..radius).chain(raw.w - radius..raw.w) {
                let i = (y as usize * raw.w as usize + x as usize) * 8;
                let c = |k: usize| table[u16::from_le_bytes([raw.bytes[i + k], raw.bytes[i + k + 1]]) as usize];
                let a = c(6).clamp(0.0, 1.0);
                if a < 0.999 {
                    let o = i / 2;
                    for k in 0..3 {
                        let v = if a > 0.0 { srgb_encode(c(k * 2) / self.white / a) } else { 0 };
                        img.px[o + k] = (v as f32 * a + 0.5) as u8;
                    }
                    img.px[o + 3] = (a * 255.0 + 0.5) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
pub fn f32_to_half(v: f32) -> u16 {
    // Nearest value by search; only used to build test images.
    let t = half_table();
    let a = v.abs();
    let (mut lo, mut hi) = (0usize, 0x7bff);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if t[mid] < a { lo = mid + 1 } else { hi = mid }
    }
    let best = if lo > 0 && (a - t[lo - 1]) < (t[lo] - a) { lo - 1 } else { lo };
    best as u16 | if v < 0.0 { 0x8000 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(px: &[[f32; 3]]) -> RawImage {
        let bytes = px
            .iter()
            .flat_map(|p| [p[0], p[1], p[2], 1.0])
            .flat_map(|v| f32_to_half(v).to_le_bytes())
            .collect();
        RawImage { w: px.len() as u32, h: 1, format: RawFormat::ScRgb16F, bytes }
    }

    #[test]
    fn sdr_content_is_bit_exact_at_any_brightness_setting() {
        for nits in [80.0, 120.0, 200.0, 240.0, 333.0, 480.0] {
            let white = nits / 80.0;
            let tm = ToneMapper::new(white, 1000.0, 0.75);
            let src: Vec<_> = (0..=255u8).map(|v| [srgb_decode(v) * white, srgb_decode(255 - v) * white, 0.0]).collect();
            let r = raw(&src);
            assert_eq!(tm.peak(&r), 1.0);
            let out = tm.convert(&r);
            for v in 0..=255u32 {
                assert_eq!(out.pixel(v, 0), [v as u8, 255 - v as u8, 0, 255], "{nits} nits");
            }
        }
    }

    #[test]
    fn highlights_stay_ordered_and_below_the_knee_nothing_moves() {
        let tm = ToneMapper::new(2.5, 800.0, 0.75);
        let src: Vec<_> = (0..64).map(|i| [i as f32 * 10.0 / 63.0; 3]).collect();
        let r = raw(&src);
        let peak = tm.peak(&r);
        assert!((peak - 4.0).abs() < 0.05, "peak {peak}");
        let out = tm.convert(&r);
        let v: Vec<u8> = (0..64).map(|x| out.pixel(x, 0)[0]).collect();
        assert!(v.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(v[63], 255);
        assert!(v[40] < 255 && v[40] > v[20], "highlight detail must survive");
        let dark = 0.5;
        let r2 = raw(&[[dark * 2.5; 3], [10.0; 3]]);
        assert_eq!(tm.convert(&r2).pixel(0, 0)[0], srgb_encode(dark));
    }

    #[test]
    fn highlight_hue_is_kept() {
        let tm = ToneMapper::new(2.5, 800.0, 0.75);
        let out = tm.convert(&raw(&[[10.0, 5.0, 0.0], [10.0, 10.0, 10.0]]));
        let p = out.pixel(0, 0);
        let ratio = srgb_decode(p[1]) / srgb_decode(p[0]);
        assert!((ratio - 0.5).abs() < 0.02, "ratio {ratio}");
    }

    #[test]
    fn shoulder_is_continuous_and_monotonic() {
        for peak in [1.0, 1.01, 1.5, 4.0, 12.0] {
            assert!((shoulder(0.7501, 0.75, peak) - 0.7501).abs() < 1e-3);
            assert!((shoulder(peak, 0.75, peak) - 1.0).abs() < 1e-4);
            let mut last = 0.0;
            for i in 0..2000 {
                let y = shoulder(i as f32 * 0.01, 0.75, peak);
                assert!(y >= last - 1e-6 && y <= 1.0 + 1e-6);
                last = y;
            }
        }
    }

    #[test]
    fn odd_values_do_not_break_it() {
        let tm = ToneMapper::new(2.5, 800.0, 0.75);
        let mut r = raw(&[[-0.5, 1.0, 0.2], [0.0; 3], [0.0; 3]]);
        r.bytes[8..10].copy_from_slice(&0x7c00u16.to_le_bytes()); // +infinity
        r.bytes[16..18].copy_from_slice(&0x7e00u16.to_le_bytes()); // NaN
        let out = tm.convert(&r);
        assert_eq!(out.pixel(0, 0)[0], 0);
        assert_eq!(out.pixel(1, 0)[0], 255);
        assert_eq!(out.pixel(2, 0), [0, 0, 0, 255]);
    }
}
