//! Reads the text in a picture with the recognition that is part of Windows. It works without a network connection.

use crate::image8::Image8;
use anyhow::{Context, Result};
use rayon::prelude::*;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;

/// Windows misses most text of normal size on a screen, but reads it well when it is enlarged. Measured with 90
/// pictures in five fonts from 11 to 32 pixels: 13 % wrong characters at the original size, 5.5 % with this.
const ENLARGE: f32 = 3.0;
/// Keeps whole screens from taking too much time and memory. Their text is larger anyway.
const MAX_PIXELS: f32 = 40e6;

/// A word and where it is, in pixels of the picture that was read.
struct Word {
    text: String,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
}

/// The text from top to bottom, with one line for each row and a tab between columns. Empty if there is none.
/// The calling thread needs `init_thread`.
pub fn read(img: &Image8) -> Result<String> {
    let engine = engine()?;
    let limit = OcrEngine::MaxImageDimension()? as f32;
    let (w, h) = (img.w as f32, img.h as f32);
    let k = ENLARGE.min(limit / w.max(h)).min((MAX_PIXELS / (w * h)).sqrt());
    let (w, h) = (((w * k) as u32).max(1), ((h * k) as u32).max(1));
    let writer = DataWriter::new()?;
    writer.WriteBytes(&enlarged_bgra(img, w, h))?;
    let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&writer.DetachBuffer()?, BitmapPixelFormat::Bgra8, w as i32, h as i32)?;
    let mut lines = Vec::new();
    for line in engine.RecognizeAsync(&bitmap)?.join()?.Lines()? {
        let mut words = Vec::new();
        for w in line.Words()? {
            let r = w.BoundingRect()?;
            words.push(Word { text: w.Text()?.to_string(), l: r.X, t: r.Y, r: r.X + r.Width, b: r.Y + r.Height });
        }
        lines.push(words);
    }
    Ok(layout(lines))
}

/// Uses the first of the user's Windows languages that can be recognized, else any that is installed.
fn engine() -> Result<OcrEngine> {
    if let Ok(e) = OcrEngine::TryCreateFromUserProfileLanguages() {
        return Ok(e);
    }
    let any = OcrEngine::AvailableRecognizerLanguages()?.into_iter().next();
    any.and_then(|l| OcrEngine::TryCreateFromLanguage(&l).ok())
        .context("Windows has no text recognition installed. Add a language in the Windows settings under Time & language")
}

/// Puts the words back into rows. Windows splits a row at wide gaps and may return the parts in any order.
fn layout(lines: Vec<Vec<Word>>) -> String {
    struct Row {
        t: f32,
        b: f32,
        words: Vec<Word>,
    }
    let mut parts: Vec<Row> = lines
        .into_iter()
        .filter(|w| !w.is_empty())
        .map(|words| Row {
            t: words.iter().fold(f32::MAX, |a, w| a.min(w.t)),
            b: words.iter().fold(f32::MIN, |a, w| a.max(w.b)),
            words,
        })
        .collect();
    parts.sort_by(|a, b| (a.t + a.b).total_cmp(&(b.t + b.b)));
    let mut rows: Vec<Row> = Vec::new();
    for p in parts {
        match rows.last_mut() {
            // Measured against the taller one, so small lines next to a large heading stay apart.
            Some(r) if r.b.min(p.b) - r.t.max(p.t) > 0.4 * (r.b - r.t).max(p.b - p.t) => {
                (r.t, r.b) = (r.t.min(p.t), r.b.max(p.b));
                r.words.extend(p.words);
            }
            _ => rows.push(p),
        }
    }
    let row_text = |mut row: Row| {
        row.words.sort_by(|a, b| a.l.total_cmp(&b.l));
        let mut out = String::new();
        let mut end = f32::MAX;
        for w in &row.words {
            if w.l - end > 2.0 * (row.b - row.t) {
                out.push('\t');
            } else if !out.is_empty() && !(out.ends_with(is_cjk) && w.text.starts_with(is_cjk)) {
                out.push(' ');
            }
            out.push_str(&w.text);
            end = w.r;
        }
        out
    };
    rows.into_iter().map(row_text).collect::<Vec<_>>().join("\r\n")
}

/// Chinese and Japanese are written without spaces, but Windows returns every character as a word.
fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ffef}')
}

/// Resizes with smooth (Catmull-Rom) steps between the pixels, which was read more reliably than linear ones.
fn enlarged_bgra(img: &Image8, w: u32, h: u32) -> Vec<u8> {
    // For every new pixel the four old ones around it and how much each of them counts.
    let steps = |new: u32, old: u32| -> Vec<([u32; 4], [f32; 4])> {
        (0..new)
            .map(|v| {
                let s = ((v as f32 + 0.5) * old as f32 / new as f32 - 0.5).clamp(0.0, (old - 1) as f32);
                let (i, f) = (s as i32, s.fract());
                let (f2, f3) = (f * f, f * f * f);
                (
                    [-1, 0, 1, 2].map(|d| (i + d).clamp(0, old as i32 - 1) as u32),
                    [-0.5 * f + f2 - 0.5 * f3, 1.0 - 2.5 * f2 + 1.5 * f3, 0.5 * f + 2.0 * f2 - 1.5 * f3, -0.5 * f2 + 0.5 * f3],
                )
            })
            .collect()
    };
    let (xs, ys) = (steps(w, img.w), steps(h, img.h));
    let mut out = vec![255; w as usize * h as usize * 4];
    out.par_chunks_exact_mut(w as usize * 4).zip(&ys).for_each_init(
        || vec![[0f32; 3]; img.w as usize],
        |rows, (line, (yi, yw))| {
            // First from top to bottom, then from left to right.
            for (x, sum) in rows.iter_mut().enumerate() {
                *sum = [0.0; 3];
                for (y, k) in yi.iter().zip(yw) {
                    let p = img.pixel(x as u32, *y);
                    (0..3).for_each(|c| sum[c] += p[c] as f32 * k);
                }
            }
            for (p, (xi, xw)) in line.chunks_exact_mut(4).zip(&xs) {
                for c in 0..3 {
                    let v: f32 = xi.iter().zip(xw).map(|(x, k)| rows[*x as usize][c] * k).sum();
                    p[2 - c] = (v + 0.5) as u8;
                }
            }
        },
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Words of ten pixels height, each letter ten wide.
    fn line(y: f32, words: &[(f32, &str)]) -> Vec<Word> {
        let word = |&(x, s): &(f32, &str)| Word { text: s.into(), l: x, t: y, r: x + 10.0 * s.chars().count() as f32, b: y + 10.0 };
        words.iter().map(word).collect()
    }

    #[test]
    fn parts_of_a_row_come_back_together_in_order() {
        // The order Windows really returned for a line of code.
        let parts = vec![line(0.0, &[(0.0, "fn"), (30.0, "main")]), line(31.0, &[(90.0, "iter()")]), line(30.0, &[(20.0, "total"), (75.0, "=")])];
        assert_eq!(layout(parts), "fn main\r\ntotal = iter()");
    }

    #[test]
    fn columns_are_separated_by_tabs() {
        let parts = vec![
            line(0.0, &[(0.0, "Name")]),
            line(20.0, &[(0.0, "Anna"), (45.0, "B.")]),
            line(0.0, &[(200.0, "Price")]),
            line(21.0, &[(200.0, "9.50")]),
        ];
        assert_eq!(layout(parts), "Name\tPrice\r\nAnna B.\t9.50");
    }

    #[test]
    fn small_lines_next_to_a_large_heading_stay_apart() {
        let big = vec![Word { text: "Big".into(), l: 0.0, t: 0.0, r: 90.0, b: 40.0 }];
        assert_eq!(layout(vec![big, line(4.0, &[(100.0, "one")]), line(26.0, &[(100.0, "two")])]), "one\r\nBig\r\ntwo");
    }

    #[test]
    fn japanese_gets_no_spaces_but_words_next_to_it_do() {
        assert_eq!(layout(vec![line(0.0, &[(0.0, "日"), (11.0, "本"), (22.0, "語"), (36.0, "OK")])]), "日本語 OK");
        assert_eq!(layout(vec![]), "");
    }

    #[test]
    fn resizing_keeps_flat_color_and_size() {
        let img = Image8::from_px(5, 4, [10, 20, 30, 255].repeat(20));
        let big = enlarged_bgra(&img, 15, 12);
        assert_eq!(big.len(), 15 * 12 * 4);
        assert!(big.chunks_exact(4).all(|p| p == [30, 20, 10, 255]));
    }
}
