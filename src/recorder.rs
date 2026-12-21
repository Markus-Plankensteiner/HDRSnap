//! Records a screen area into memory on its own thread.

use crate::capture::{Capturer, Session, init_thread, read_texture};
use crate::frames::Frames;
use crate::geom::RectI;
use crate::tonemap::{RawFormat, ToneMapper};
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Recordings are kept in memory; stop before they get out of hand.
const MAX_BYTES: usize = 1_500_000_000;

pub struct Config {
    pub monitor: String,
    /// Desktop coordinates in physical pixels.
    pub rect: RectI,
    pub fps: u32,
    pub max_secs: u32,
    pub cursor: bool,
    pub knee: f32,
}

#[derive(Clone, Default)]
pub struct Control {
    stop: Arc<AtomicBool>,
    discard: Arc<AtomicBool>,
    elapsed_ms: Arc<AtomicU32>,
}

impl Control {
    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
    }
    pub fn cancel(&self) {
        self.discard.store(true, Relaxed);
        self.stop();
    }
    pub fn elapsed_ms(&self) -> u32 {
        self.elapsed_ms.load(Relaxed)
    }
}

/// `done` receives None when the recording was cancelled.
pub fn start(cfg: Config, done: impl FnOnce(Result<Option<Frames>>) + Send + 'static) -> Control {
    let ctl = Control::default();
    let c = ctl.clone();
    std::thread::spawn(move || {
        init_thread();
        let r = record(&cfg, &c);
        done(if c.discard.load(Relaxed) { Ok(None) } else { r.map(Some) });
    });
    ctl
}

pub fn record(cfg: &Config, ctl: &Control) -> Result<Frames> {
    let cap = Capturer::new();
    let m = cap.monitors()?.into_iter().find(|m| m.name == cfg.monitor).context("the monitor is gone")?;
    let r = cfg.rect.intersect(&m.rect);
    if r.w() < 2 || r.h() < 2 {
        bail!("the area is too small to record");
    }
    let local = r.offset(-m.rect.l, -m.rect.t);
    let session = Session::for_monitor(&m, cfg.cursor)?;
    let tone = ToneMapper::new(m.white, m.max_nits, cfg.knee);
    let mut out = Frames::new(r.w() as u32, r.h() as u32);
    let tick = Duration::from_secs_f64(1.0 / cfg.fps.clamp(1, 60) as f64);
    let opened = Instant::now();
    let mut start = opened;
    let mut next = opened;
    let mut shown_at = 0u32;
    let mut peak = None::<f32>;
    while !ctl.stop.load(Relaxed) {
        let got = session.latest();
        let now = if out.is_empty() { 0 } else { start.elapsed().as_millis() as u32 };
        if let Some(f) = got {
            let img = (|| -> Result<_> {
                let tex = Session::texture(&f)?;
                let size = f.ContentSize()?;
                if (size.Width, size.Height) != (m.rect.w(), m.rect.h()) {
                    bail!("the screen resolution changed");
                }
                let raw = read_texture(&session.gpu, &tex, local, RawFormat::ScRgb16F)?;
                f.Close()?;
                // Follow highlights gradually, otherwise a flash would make the whole picture pump.
                let want = tone.peak(&raw);
                let p = match peak {
                    None => want,
                    Some(p) => {
                        let q = p + (want - p) * if want > p { 0.3 } else { 0.08 };
                        if (q - want).abs() < 0.03 { want } else { q }
                    }
                };
                peak = Some(p);
                Ok(tone.map(&raw, p))
            })();
            match img {
                Ok(img) => {
                    if out.is_empty() {
                        start = Instant::now();
                        out.push(&img, 0);
                    } else if !out.same_as_last(&img) {
                        out.extend_last(now - shown_at);
                        shown_at = now;
                        out.push(&img, 0);
                    }
                }
                // Keep what was recorded so far when the display changes underneath.
                Err(e) if out.is_empty() => return Err(e),
                Err(_) => break,
            }
        } else if out.is_empty() && opened.elapsed() > Duration::from_secs(3) {
            bail!("Windows delivered no picture");
        }
        ctl.elapsed_ms.store(now, Relaxed);
        if now >= cfg.max_secs * 1000 || out.stored_bytes() > MAX_BYTES {
            break;
        }
        next += tick;
        let wait = next.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            next = Instant::now(); // Too slow for this rate: do not try to catch up.
        }
        std::thread::sleep(wait);
    }
    if out.is_empty() {
        bail!("nothing was recorded");
    }
    let end = start.elapsed().as_millis() as u32;
    out.extend_last(end.saturating_sub(shown_at).max(20));
    Ok(out)
}
