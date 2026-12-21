//! Turns a recording plus edits into a GIF file.

use crate::annotate::Content;
use crate::frames::Frames;
use crate::gifio::{OutFrame, encode};
use crate::image8::Image8;
use crate::render::with_renderer;
use anyhow::{Context, Result};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Segment {
    frame: usize,
    /// Position on the recording's own timeline.
    start: u32,
    len: u32,
}

/// Cuts the timeline at trim points and wherever an annotation appears or vanishes, since one stored frame
/// may cover several seconds of stillness.
fn segments(f: &Frames, c: &Content) -> Vec<Segment> {
    let total = f.duration_ms();
    let (from, to) = c.trim.unwrap_or((0, total));
    let mut cuts: Vec<u32> = c.items.iter().filter_map(|i| i.time).flat_map(|(a, b)| [a, b]).chain([from, to]).collect();
    cuts.sort_unstable();
    let mut out = Vec::new();
    let mut t = 0;
    for i in 0..f.len() {
        let end = t + f.delay(i);
        let mut a = t.max(from);
        let stop = end.min(to);
        for &c in cuts.iter().filter(|c| **c > t && **c < end).chain([&end]) {
            let b = c.min(stop);
            if b > a {
                out.push(Segment { frame: i, start: a, len: b - a });
                a = b;
            }
        }
        t = end;
    }
    out
}

pub fn output_size(f: &Frames, c: &Content, scale: f32) -> (u32, u32) {
    let (w, h) = c.crop.map_or((f.w as f32, f.h as f32), |r| (r.w, r.h));
    (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1))
}

/// Output frames as (segment, duration in ms). GIF frames shorter than 20 ms do not play correctly in any
/// program, so at higher speeds the shorter neighbour is left out.
fn timeline(segs: Vec<Segment>, speed: f64) -> Vec<(Segment, f64)> {
    let mut out: Vec<(Segment, f64)> = Vec::with_capacity(segs.len());
    for s in segs {
        let d = s.len as f64 / speed;
        match out.last_mut() {
            Some(l) if l.1 < 19.99 => {
                if d > l.1 {
                    l.0 = s;
                }
                l.1 += d;
            }
            _ => out.push((s, d)),
        }
    }
    out
}

/// Deletes the unfinished file unless the export completes, even after a crash inside it.
struct Unfinished(Option<std::path::PathBuf>);

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// `media` identifies the recording for the renderer's cache.
pub fn gif(
    f: &Frames,
    media: u64,
    c: &Content,
    speed: f64,
    scale: f32,
    path: &Path,
    progress: impl FnMut(f32) -> bool + Send,
) -> Result<()> {
    let segs = timeline(segments(f, c), speed);
    let size = output_size(f, c, scale);
    let plain = c.items.is_empty() && c.crop.is_none();
    let full = (f.w as f32, f.h as f32);
    // Write under a temporary name so a cancelled export never leaves a broken file behind.
    let tmp = path.with_extension("gif.part");
    let file = std::fs::File::create(&tmp).with_context(|| format!("could not write {}", tmp.display()))?;
    let mut guard = Unfinished(Some(tmp.clone()));
    let fetch = |i: usize| (segs[i].0, segs[i].1, f.get(segs[i].0.frame));
    let finish = |(s, delay_ms, img): (Segment, f64, Image8)| -> Result<OutFrame> {
        let mut img = if plain { img } else { with_renderer(|r| r.export(&img, media + s.frame as u64, c, full, s.start))? };
        if (img.w, img.h) != size {
            img = img.resized(size.0, size.1);
        }
        Ok(OutFrame { img, delay_ms })
    };
    // Own threads, so drawing the interface never has to wait for frames of an export.
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let pool = rayon::ThreadPoolBuilder::new().num_threads((cores - cores / 4).max(1)).build()?;
    pool.install(|| encode(std::io::BufWriter::new(file), size, segs.len(), fetch, finish, progress))?;
    std::fs::rename(&tmp, path).with_context(|| format!("could not write {}", path.display()))?;
    guard.0 = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::annotate::*;

    fn rec() -> Frames {
        let mut f = Frames::new(64, 48);
        for i in 0..4u8 {
            f.push(&Image8::from_px(64, 48, [i * 40, 100, 200, 255].repeat(64 * 48)), 1000);
        }
        f
    }

    fn mark(time: Option<(u32, u32)>) -> Item {
        Item {
            id: 1,
            shape: Shape::Hide { rect: RectF::new(10.0, 10.0, 20.0, 20.0), mode: Hide::Solid },
            style: Style { color: [255, 0, 0], size: 4.0, filled: true, outline: false },
            time,
        }
    }

    #[test]
    fn cuts_at_trim_and_annotation_times() {
        let c = Content { items: vec![mark(Some((1200, 2500)))], trim: Some((500, 3500)), ..Default::default() };
        let s: Vec<_> = segments(&rec(), &c).iter().map(|s| (s.frame, s.start, s.len)).collect();
        assert_eq!(s, [(0, 500, 500), (1, 1000, 200), (1, 1200, 800), (2, 2000, 500), (2, 2500, 500), (3, 3000, 500)]);
    }

    #[test]
    fn exported_gif_has_right_length_size_and_timed_marks() {
        let p = std::env::temp_dir().join(format!("hdrsnap_export_{}.gif", std::process::id()));
        let c = Content {
            items: vec![mark(Some((1200, 2500)))],
            trim: Some((500, 3500)),
            crop: Some(RectF::new(4.0, 4.0, 40.0, 40.0)),
        };
        gif(&rec(), 1 << 40, &c, 2.0, 0.5, &p, |_| true).unwrap();
        let g = crate::gifio::load(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!((g.w, g.h, g.duration_ms()), (20, 20, 1500));
        let red = |ms: u32| g.get(g.at(ms)).pixel(8, 8) == [255, 0, 0, 255];
        assert!(!red(100) && !red(340) && red(400) && red(900) && !red(1100));
    }

    #[test]
    fn fast_playback_keeps_its_speed() {
        // One second at 50 frames per second, twice as fast: 25 frames of 20 ms.
        let mut f = Frames::new(16, 16);
        for i in 0..50u8 {
            f.push(&Image8::from_px(16, 16, [i, 0, 0, 255].repeat(256)), 20);
        }
        let p = std::env::temp_dir().join(format!("hdrsnap_fast_{}.gif", std::process::id()));
        gif(&f, 3 << 40, &Content::default(), 2.0, 1.0, &p, |_| true).unwrap();
        let g = crate::gifio::load(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!((g.len(), g.duration_ms()), (25, 500));
        // A short flash before a long still must not replace the still.
        let s = |frame, len| Segment { frame, start: 0, len };
        let t = timeline(vec![s(0, 100), s(1, 10), s(2, 3000)], 1.0);
        assert_eq!(t.iter().map(|x| (x.0.frame, x.1)).collect::<Vec<_>>(), [(0, 100.0), (2, 3010.0)]);
    }

    #[test]
    fn many_pixelated_frames_do_not_trip_over_each_other() {
        let mut f = Frames::new(640, 480);
        for i in 0..64u8 {
            f.push(&Image8::from_px(640, 480, [i, 100, 200, 255].repeat(640 * 480)), 40);
        }
        let hide = |id, mode| Item {
            id,
            shape: Shape::Hide { rect: RectF::new(10.0 * id as f32, 10.0, 600.0, 440.0), mode },
            style: Style { color: [0, 0, 0], size: 6.0, filled: false, outline: false },
            time: None,
        };
        let c = Content { items: vec![hide(1, Hide::Pixelate), hide(2, Hide::Blur)], ..Default::default() };
        let p = std::env::temp_dir().join(format!("hdrsnap_pixel_{}.gif", std::process::id()));
        gif(&f, 4 << 40, &c, 1.0, 1.0, &p, |_| true).unwrap();
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn cancelling_leaves_no_file() {
        let p = std::env::temp_dir().join(format!("hdrsnap_cancel_{}.gif", std::process::id()));
        assert!(gif(&rec(), 2 << 40, &Content::default(), 1.0, 1.0, &p, |_| false).is_err());
        assert!(!p.exists() && !p.with_extension("gif.part").exists());
    }
}
