//! Reads the text in a picture with the recognition that is part of Windows. It works without a network connection.
//!
//! Windows is good at dark text on a light page, but fails on outlined, shadowed or colored text over a busy
//! background. So it gets the picture several times, each time cleaned up in another way, and the readings vote.
//! Measured with 240 pictures of such text: one reading gets 60 % of them completely right, the vote 82 %.

use crate::image8::Image8;
use anyhow::{Context, Result};
use rayon::prelude::*;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;

/// Windows misses most text of normal size on a screen, but reads it well when it is enlarged. Measured with 90
/// pictures in five fonts from 11 to 32 pixels: 13 % wrong characters at the original size, 5.5 % with this.
const ENLARGE: f32 = 3.0;
/// Keeps whole screens quick. More did not read any better there, because large screens have larger text.
const MAX_PIXELS: f32 = 18e6;
/// Pixels that are recognized at the same time. Windows needs about 7 bytes of memory for each.
const MAX_AT_ONCE: f32 = 90e6;

/// A word and where it is, in pixels of the picture.
#[derive(Clone, Debug)]
struct Word {
    text: String,
    l: f32,
    t: f32,
    r: f32,
    b: f32,
}

/// The words in a picture, line by line.
type Lines = Vec<Vec<Word>>;

/// The text from top to bottom, with one line for each row and a tab between columns. Empty if there is none.
/// The calling thread needs `init_thread`.
pub fn read(img: &Image8) -> Result<String> {
    let limit = OcrEngine::MaxImageDimension()? as f32;
    let (w, h) = (img.w as f32, img.h as f32);
    let most = (limit / w.max(h)).min((MAX_PIXELS / (w * h)).sqrt());
    let versions = versions(img);
    let at_once = (MAX_AT_ONCE / (w * h * most.min(ENLARGE).powi(2))).clamp(1.0, versions.len() as f32) as usize;
    let mut readings = Vec::new();
    for part in versions.chunks(at_once) {
        // They run at the same time. Each needs its own engine, because one does not start a second picture before
        // the first is done.
        let started: Vec<_> = part
            .iter()
            .map(|(clean, scale)| {
                let k = scale.min(most);
                let (w, h) = (((w * k) as u32).max(1), ((h * k) as u32).max(1));
                let writer = DataWriter::new()?;
                writer.WriteBytes(&enlarged(&clean.apply(img), img.w, img.h, w, h))?;
                let (px, gray) = (writer.DetachBuffer()?, BitmapPixelFormat::Gray8);
                let bitmap = SoftwareBitmap::CreateCopyFromBuffer(&px, gray, w as i32, h as i32)?;
                let engine = engine()?;
                Ok((engine.RecognizeAsync(&bitmap)?, k, engine))
            })
            .collect::<Result<_>>()?;
        for (job, k, _engine) in started {
            let mut lines = Vec::new();
            let result = job.join()?;
            for line in result.Lines()? {
                let mut words = Vec::new();
                for w in line.Words()? {
                    let r = w.BoundingRect()?;
                    let (l, t, r, b) = (r.X / k, r.Y / k, (r.X + r.Width) / k, (r.Y + r.Height) / k);
                    words.push(Word { text: w.Text()?.to_string(), l, t, r, b });
                }
                lines.push(words);
            }
            // There is no angle without text.
            let angle = result.TextAngle().and_then(|a| a.Value()).unwrap_or(0.0);
            readings.push((angle as f32, lines));
        }
    }
    Ok(vote(same_angle(readings, (w / 2.0, h / 2.0))))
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

// ---- versions of the picture

/// Ways to make one brightness out of the three colors.
#[derive(Clone, Copy, Debug)]
enum Clean {
    /// As the eye sees it.
    Brightness,
    /// The darkest of the three. Only white stays bright, so white text stands out from everything colorful.
    Darkest,
    /// How colorful it is, no matter how bright.
    Colorful,
    /// Black where the picture has this color, white from this distance on. Cuts out text of a single color.
    Near([f32; 3], f32),
}

impl Clean {
    fn apply(self, img: &Image8) -> Vec<u8> {
        img.px
            .par_chunks_exact(4)
            .map(|p| match self {
                Clean::Brightness => ((p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114 + 500) / 1000) as u8,
                Clean::Darkest => p[0].min(p[1]).min(p[2]),
                Clean::Colorful => p[0].max(p[1]).max(p[2]) - p[0].min(p[1]).min(p[2]),
                Clean::Near(c, radius) => {
                    let d2: f32 = (0..3).map(|i| (p[i] as f32 - c[i]).powi(2)).sum();
                    (d2.sqrt() / radius * 255.0).min(255.0) as u8
                }
            })
            .collect()
    }
}

/// What to read and how much to enlarge it. Chosen one after the other by how much each improved the vote.
fn versions(img: &Image8) -> Vec<(Clean, f32)> {
    let mut v = vec![
        (Clean::Brightness, ENLARGE),
        (Clean::Brightness, 2.0),
        (Clean::Darkest, ENLARGE),
        (Clean::Colorful, ENLARGE),
        (Clean::Near([0.0; 3], 110.0), ENLARGE),
    ];
    let colors = main_colors(img);
    v.extend(colors.iter().map(|c| (Clean::Near(*c, 110.0), ENLARGE)));
    // Outlines and shadows stay out of this one.
    v.extend(colors.first().map(|c| (Clean::Near(*c, 60.0), ENLARGE)));
    v
}

/// The three most frequent colors that differ clearly from each other. One of them is often the text.
fn main_colors(img: &Image8) -> Vec<[f32; 3]> {
    let mut bins = vec![(0u32, [0f32; 3]); 4096];
    for p in img.px.chunks_exact(4) {
        let b = &mut bins[(p[0] as usize >> 4) << 8 | (p[1] as usize >> 4) << 4 | p[2] as usize >> 4];
        b.0 += 1;
        (0..3).for_each(|c| b.1[c] += p[c] as f32);
    }
    bins.sort_by_key(|b| std::cmp::Reverse(b.0));
    let mut out: Vec<[f32; 3]> = Vec::new();
    for (n, sum) in bins.into_iter().take_while(|b| b.0 >= 8) {
        let c = sum.map(|s| s / n as f32);
        if out.iter().all(|o| (0..3).map(|i| (o[i] - c[i]).powi(2)).sum::<f32>() > 64.0 * 64.0) {
            out.push(c);
            if out.len() == 3 {
                break;
            }
        }
    }
    out
}

/// Resizes with smooth (Catmull-Rom) steps between the pixels, which was read more reliably than linear ones.
fn enlarged(px: &[u8], old_w: u32, old_h: u32, w: u32, h: u32) -> Vec<u8> {
    // For every new pixel the four old ones around it and how much each of them counts.
    let steps = |new: u32, old: u32| -> Vec<([usize; 4], [f32; 4])> {
        (0..new)
            .map(|v| {
                let s = ((v as f32 + 0.5) * old as f32 / new as f32 - 0.5).clamp(0.0, (old - 1) as f32);
                let (i, f) = (s as i32, s.fract());
                let (f2, f3) = (f * f, f * f * f);
                (
                    [-1, 0, 1, 2].map(|d| (i + d).clamp(0, old as i32 - 1) as usize),
                    [-0.5 * f + f2 - 0.5 * f3, 1.0 - 2.5 * f2 + 1.5 * f3, 0.5 * f + 2.0 * f2 - 1.5 * f3, -0.5 * f2 + 0.5 * f3],
                )
            })
            .collect()
    };
    let (xs, ys) = (steps(w, old_w), steps(h, old_h));
    let old_w = old_w as usize;
    let mut out = vec![0; w as usize * h as usize];
    out.par_chunks_exact_mut(w as usize).zip(&ys).for_each_init(
        || vec![0f32; old_w],
        |line, (out, (yi, yw))| {
            // First from top to bottom, then from left to right.
            for (x, sum) in line.iter_mut().enumerate() {
                *sum = yi.iter().zip(yw).map(|(y, k)| px[y * old_w + x] as f32 * k).sum();
            }
            for (p, (xi, xw)) in out.iter_mut().zip(&xs) {
                *p = (xi.iter().zip(xw).map(|(x, k)| line[*x] * k).sum::<f32>() + 0.5) as u8;
            }
        },
    );
    out
}

// ---- words to text

struct Row {
    t: f32,
    b: f32,
    words: Vec<Word>,
}

impl Row {
    /// The words between gaps as wide as those between the columns of a table.
    fn columns(self) -> Vec<Vec<Word>> {
        let gap = 2.0 * (self.b - self.t);
        let mut out: Vec<Vec<Word>> = Vec::new();
        for w in self.words {
            match out.last_mut() {
                Some(c) if w.l - c[c.len() - 1].r <= gap => c.push(w),
                _ => out.push(vec![w]),
            }
        }
        out
    }
}

/// Puts the words back into rows. Windows splits a row at wide gaps and may return the parts in any order.
fn rows(lines: Lines) -> Vec<Row> {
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
    for r in &mut rows {
        r.words.sort_by(|a, b| a.l.total_cmp(&b.l));
    }
    rows
}

fn layout(lines: Lines) -> String {
    let row = |r: Row| {
        let near = 0.35 * (r.b - r.t);
        let column = |words: Vec<Word>| {
            let mut out = String::new();
            for (i, w) in words.iter().enumerate() {
                // Windows also splits code at its punctuation, as in "sum ( ) ;".
                let punctuation = out.ends_with(['(', '[']) || w.text.starts_with([')', ']', '.', ',', ';', ':']);
                let cjk = out.ends_with(is_cjk) && w.text.starts_with(is_cjk);
                if i > 0 && !cjk && !(punctuation && w.l - words[i - 1].r < near) {
                    out.push(' ');
                }
                out.push_str(&w.text);
            }
            out
        };
        r.columns().into_iter().map(column).collect::<Vec<_>>().join("\t")
    };
    rows(lines).into_iter().map(row).collect::<Vec<_>>().join("\r\n")
}

/// Chinese and Japanese are written without spaces, but Windows returns every character as a word.
fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3000}'..='\u{30ff}' | '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{ff00}'..='\u{ffef}')
}

// ---- the vote

/// Windows turns every version until its text looks straight to it, and reports the places in the turned picture. It
/// is sometimes wrong by several degrees, so this turns all of them to the angle that most of the words have.
fn same_angle(readings: Vec<(f32, Lines)>, center: (f32, f32)) -> Vec<Lines> {
    let mut angles: Vec<f32> = readings.iter().flat_map(|(a, l)| vec![*a; l.iter().map(Vec::len).sum()]).collect();
    angles.sort_by(f32::total_cmp);
    let common = angles.get(angles.len() / 2).copied().unwrap_or(0.0);
    let turn = |angle: f32, mut lines: Lines| {
        let (sin, cos) = (angle - common).to_radians().sin_cos();
        for w in lines.iter_mut().flatten() {
            let (x, y) = ((w.l + w.r) / 2.0 - center.0, (w.t + w.b) / 2.0 - center.1);
            let (dx, dy) = (x * cos - y * sin - x, x * sin + y * cos - y);
            (w.l, w.r, w.t, w.b) = (w.l + dx, w.r + dx, w.t + dy, w.b + dy);
        }
        lines
    };
    readings.into_iter().map(|(a, l)| turn(a, l)).collect()
}

/// A piece of a row in one of the readings.
struct Piece {
    reading: usize,
    words: Vec<Word>,
    at: [f32; 4],
}

impl Piece {
    fn new(reading: usize, words: Vec<Word>) -> Piece {
        let least = |f: fn(&Word) -> f32| words.iter().map(f).fold(f32::MAX, f32::min);
        let most = |f: fn(&Word) -> f32| words.iter().map(f).fold(f32::MIN, f32::max);
        Piece { reading, at: [least(|w| w.l), least(|w| w.t), most(|w| w.r), most(|w| w.b)], words }
    }

    /// On the same spot of the picture, so probably the same text.
    fn meets(&self, o: &Piece) -> bool {
        let ([l, t, r, b], [ol, ot, or, ob]) = (self.at, o.at);
        b.min(ob) - t.max(ot) > 0.5 * (b - t).min(ob - ot) && r.min(or) > l.max(ol)
    }
}

/// Decides separately for every spot with text, because each reading may be right somewhere else.
fn vote(readings: Vec<Lines>) -> String {
    let mut spots: Vec<Vec<Piece>> = Vec::new();
    for (i, r) in readings.into_iter().enumerate() {
        for words in rows(r).into_iter().flat_map(Row::columns) {
            let p = Piece::new(i, words);
            let (hit, rest) = spots.into_iter().partition(|s: &Vec<Piece>| s.iter().any(|o| o.meets(&p)));
            spots = rest;
            spots.push(hit.into_iter().flatten().chain([p]).collect());
        }
    }
    let decide = |mut spot: Vec<Piece>| {
        spot.sort_by_key(|p| p.reading);
        // Single readings can be far off, the one in the middle is not.
        let [l, t, r, b] = [0, 1, 2, 3].map(|side| {
            let mut v: Vec<f32> = spot.iter().map(|p| p.at[side]).collect();
            v.sort_by(f32::total_cmp);
            v[v.len() / 2]
        });
        let text = |same: &[Piece]| layout(same.iter().map(|p| p.words.clone()).collect());
        let texts = spot.chunk_by(|a, b| a.reading == b.reading).map(text);
        winner(texts.collect()).map(|text| vec![Word { text, l, t, r, b }])
    };
    layout(spots.into_par_iter().filter_map(decide).collect())
}

/// The text most like all the others. Complete ones are preferred, and ones without odd characters.
fn winner(texts: Vec<String>) -> Option<String> {
    let texts: Vec<Vec<char>> = texts.into_iter().map(|t| t.chars().collect()).collect();
    let longest = texts.iter().map(Vec::len).max()?;
    let score = |i: usize| {
        let t = &texts[i];
        let agree: f32 = texts.iter().enumerate().map(|(k, o)| if k == i { 0.3 } else { similarity(t, o) }).sum();
        let usual = t.iter().filter(|c| c.is_alphanumeric() || " .,:-/()\t\r\n".contains(**c)).count() as f32;
        // Windows returns this one for shapes it cannot tell.
        let unknown = t.iter().filter(|c| **c == '\u{fffd}').count() as f32;
        agree * (t.len() as f32 / longest as f32).sqrt() * ((usual - 2.0 * unknown) / t.len() as f32).max(0.05)
    };
    // The earlier one wins a tie. The first reading is the plain picture.
    let best = (0..texts.len()).map(|i| (score(i), i)).reduce(|a, b| if b.0 > a.0 { b } else { a })?.1;
    Some(texts[best].iter().collect())
}

/// 1 for the same text, 0 for nothing in common, from the number of characters to change (Levenshtein).
fn similarity(a: &[char], b: &[char]) -> f32 {
    if a == b {
        return 1.0;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, c) in a.iter().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, d) in b.iter().enumerate() {
            let cost = (diagonal + (c != d) as usize).min(row[j] + 1).min(row[j + 1] + 1);
            diagonal = std::mem::replace(&mut row[j + 1], cost);
        }
    }
    1.0 - row[b.len()] as f32 / a.len().max(b.len()) as f32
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
    fn the_most_common_reading_wins_even_against_the_first() {
        let r = |s: &str| vec![line(0.0, &[(0.0, s)])];
        assert_eq!(vote(vec![r("EAfrLLG3BS"), r("XA7LG3BS"), vec![], r("XA7L&3BS"), r("XA7LG3BS")]), "XA7LG3BS");
        assert_eq!(vote(vec![vec![], vec![]]), "");
    }

    #[test]
    fn a_complete_reading_beats_parts_of_it() {
        let part = || vec![line(0.0, &[(50.0, "WINTER")])];
        let all = || vec![line(0.0, &[(0.0, "OCEAN"), (55.0, "WINTER")])];
        assert_eq!(vote(vec![part(), all(), all(), part()]), "OCEAN WINTER");
    }

    #[test]
    fn every_spot_is_decided_on_its_own() {
        // One version of the picture shows only the title, another only the table below it.
        let title = || line(0.0, &[(0.0, "Title")]);
        let table = || vec![line(20.0, &[(0.0, "Name")]), line(20.0, &[(200.0, "Price")])];
        assert_eq!(vote(vec![table(), vec![title()], [vec![title()], table()].concat()]), "Title\r\nName\tPrice");
    }

    #[test]
    fn spaces_before_punctuation_go_only_when_they_are_narrow() {
        let code = vec![line(0.0, &[(0.0, "sum"), (32.0, "("), (44.0, "x"), (56.0, ")"), (68.0, ";")])];
        assert_eq!(layout(code), "sum (x);");
        assert_eq!(layout(vec![line(0.0, &[(0.0, "a"), (15.0, ".5")])]), "a .5");
    }

    #[test]
    fn a_wrongly_turned_reading_lands_on_the_same_spot() {
        // What Windows really returned for a button left of the middle: 19 pixels too high, with -10.5 degrees.
        let word = |t: f32, b: f32| vec![vec![Word { text: "Cancel".into(), l: 86.0, t, r: 121.0, b }]];
        let r = same_angle(vec![(0.0, word(24.0, 33.0)), (0.0, word(24.0, 33.0)), (-10.5, word(5.0, 20.0))], (192.0, 30.0));
        assert_eq!(r[0][0][0].t, 24.0);
        assert!((r[2][0][0].t - 21.0).abs() < 1.0, "{:?}", r[2]);
        assert_eq!(vote(r), "Cancel");
        // Slanted text stays turned, so its rows stay rows.
        let r = same_angle(vec![(5.0, word(24.0, 33.0)), (5.0, word(24.0, 33.0))], (192.0, 30.0));
        assert_eq!(r[0][0][0].t, 24.0);
    }

    #[test]
    fn similarity_counts_changed_characters() {
        let s = |a: &str, b: &str| similarity(&a.chars().collect::<Vec<_>>(), &b.chars().collect::<Vec<_>>());
        assert_eq!(s("abcd", "abcd"), 1.0);
        assert_eq!(s("abcd", "abxd"), 0.75);
        assert_eq!(s("abcd", "abd"), 0.75);
        assert_eq!(s("ab", "xy"), 0.0);
    }

    #[test]
    fn frequent_colors_are_found_and_cut_out() {
        // Mostly blue with some yellow, and one odd pixel that does not count.
        let mut px = [10, 20, 200, 255].repeat(100);
        px.extend([250, 220, 10, 255].repeat(20));
        px.extend([0, 255, 0, 255]);
        let img = Image8::from_px(121, 1, px);
        assert_eq!(main_colors(&img), [[10.0, 20.0, 200.0], [250.0, 220.0, 10.0]]);
        let cut = Clean::Near([250.0, 220.0, 10.0], 110.0).apply(&img);
        assert_eq!((cut[0], cut[110]), (255, 0));
    }

    #[test]
    fn resizing_keeps_flat_color_and_size() {
        let big = enlarged(&[77; 20], 5, 4, 15, 12);
        assert_eq!(big.len(), 15 * 12);
        assert!(big.iter().all(|p| *p == 77));
    }
}
