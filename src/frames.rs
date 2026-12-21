//! Compressed in-memory storage for recordings.
//!
//! Screen recordings change little between frames, so each frame is cut into horizontal strips and only the
//! strips that changed are stored, as the difference from the frame before. Every `KEY` frames a full one is
//! kept for quick seeking.

use crate::image8::Image8;
use rayon::prelude::*;
use std::sync::Mutex;

const KEY: usize = 32;

struct Stored {
    /// One entry per strip, None where nothing changed.
    strips: Vec<Option<Vec<u8>>>,
    delay_ms: u32,
}

#[derive(Default)]
pub struct Frames {
    pub w: u32,
    pub h: u32,
    list: Vec<Stored>,
    last: Vec<u8>,
    bytes: usize,
    /// Recently decoded frames. Several, because a preview, the editor and an export may read at once.
    cache: Mutex<Vec<(usize, Vec<u8>)>>,
}

fn xor(a: &mut [u8], b: &[u8]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x ^= y;
    }
}

impl Frames {
    pub fn new(w: u32, h: u32) -> Self {
        Self { w, h, ..Default::default() }
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// Bytes per strip. About 48 strips, but none so small that splitting costs more than it saves.
    fn strip(&self) -> usize {
        self.w as usize * 4 * (self.h as usize).div_ceil(48).max(8)
    }

    pub fn push(&mut self, img: &Image8, delay_ms: u32) {
        assert_eq!((img.w, img.h), (self.w, self.h));
        let strip = self.strip();
        let key = self.list.len().is_multiple_of(KEY);
        self.last.resize(img.px.len(), 0);
        let strips: Vec<Option<Vec<u8>>> = self
            .last
            .par_chunks_mut(strip)
            .zip(img.px.par_chunks(strip))
            .map(|(old, new)| {
                if !key && old == new {
                    return None;
                }
                let data = if key {
                    lz4_flex::compress(new)
                } else {
                    xor(old, new);
                    lz4_flex::compress(old)
                };
                old.copy_from_slice(new);
                Some(data)
            })
            .collect();
        self.bytes += strips.iter().flatten().map(Vec::len).sum::<usize>();
        self.list.push(Stored { strips, delay_ms });
    }

    /// Applies frame `i` to `px`, which holds the frame before (or anything if `i` is a full frame).
    fn apply(&self, i: usize, px: &mut [u8]) {
        let key = i.is_multiple_of(KEY);
        px.par_chunks_mut(self.strip()).zip(&self.list[i].strips).for_each(|(out, data)| {
            let Some(data) = data else { return };
            if key {
                lz4_flex::decompress_into(data, out).expect("recording data");
            } else {
                xor(out, &lz4_flex::decompress(data, out.len()).expect("recording data"));
            }
        });
    }

    /// Whether `img` equals the newest stored frame.
    pub fn same_as_last(&self, img: &Image8) -> bool {
        let strip = self.strip();
        !self.list.is_empty() && self.last.par_chunks(strip).zip(img.px.par_chunks(strip)).all(|(a, b)| a == b)
    }

    pub fn extend_last(&mut self, ms: u32) {
        if let Some(f) = self.list.last_mut() {
            f.delay_ms += ms;
        }
    }

    pub fn delay(&self, i: usize) -> u32 {
        self.list[i].delay_ms
    }

    pub fn get(&self, i: usize) -> Image8 {
        let key = i / KEY * KEY;
        // Continue from the closest frame at hand. The lock is not held while decoding.
        let hit = {
            let mut c = self.cache.lock().unwrap();
            let best = (0..c.len()).filter(|&n| c[n].0 <= i && c[n].0 >= key).max_by_key(|&n| c[n].0);
            best.map(|n| c.remove(n))
        };
        let (from, mut px) = match hit {
            Some((n, px)) => (n + 1, px),
            None => (key, vec![0; self.w as usize * self.h as usize * 4]),
        };
        for n in from..=i {
            self.apply(n, &mut px);
        }
        let img = Image8::from_px(self.w, self.h, px.clone());
        let mut c = self.cache.lock().unwrap();
        if c.len() >= 3 {
            c.remove(0);
        }
        c.push((i, px));
        img
    }

    /// A small copy with at most ten pictures per second, for previews. None when `stop` returns true.
    pub fn miniature(&self, w: u32, h: u32, stop: impl Fn() -> bool) -> Option<Frames> {
        const STEP: u32 = 100;
        let mut out: Option<Frames> = None;
        let mut last = usize::MAX;
        for t in (0..self.duration_ms().max(1)).step_by(STEP as usize) {
            if stop() {
                return None;
            }
            let i = self.at(t);
            if let Some(o) = out.as_mut().filter(|_| i == last) {
                o.extend_last(STEP);
                continue;
            }
            last = i;
            let img = self.get(i);
            let (a, b) = img.fit(w, h);
            let img = img.resized(a, b);
            out.get_or_insert_with(|| Frames::new(a, b)).push(&img, STEP);
        }
        out
    }

    pub fn duration_ms(&self) -> u32 {
        self.list.iter().map(|f| f.delay_ms).sum()
    }

    pub fn start_ms(&self, i: usize) -> u32 {
        self.list[..i.min(self.list.len())].iter().map(|f| f.delay_ms).sum()
    }

    /// Index of the frame visible at `ms`.
    pub fn at(&self, ms: u32) -> usize {
        let mut t = 0;
        for (i, f) in self.list.iter().enumerate() {
            t += f.delay_ms;
            if ms < t {
                return i;
            }
        }
        self.list.len().saturating_sub(1)
    }

    pub fn stored_bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(i: usize) -> Image8 {
        let mut f = Image8::from_px(40, 30, [200, 210, 220, 255].repeat(1200));
        for k in 0..20 {
            f.px[(i * 7 + k * 40) % 4800] = i as u8;
        }
        f
    }

    #[test]
    fn random_access_matches_what_went_in() {
        let mut s = Frames::new(40, 30);
        for i in 0..100 {
            s.push(&frame(i), 50);
        }
        for i in [0, 99, 31, 32, 33, 5, 6, 64, 63, 98, 1] {
            assert_eq!(s.get(i), frame(i), "frame {i}");
        }
        assert_eq!((s.at(0), s.at(49), s.at(50), s.at(4999), s.at(9999)), (0, 0, 1, 99, 99));
        assert!(s.stored_bytes() < 40 * 30 * 4 * 100 / 10);
    }
}
