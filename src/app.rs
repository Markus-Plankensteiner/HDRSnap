//! Ties everything together on the interface thread.

use crate::annotate::Content;
use crate::editor::{Editor, Media, TOOLS, hidden_tools, next_media_id};
use crate::frames::Frames;
use crate::geom::RectI;
use crate::image8::{Image8, write_file};
use crate::overlay::Media as Kind;
use crate::settings::{self, Highlights, Magnifier, Settings};
use crate::shell::{self, Cmd, Event, HotkeyState, Shell};
use crate::ui::*;
use crate::{clipboard, export, ocr, recorder, winutil};
use anyhow::Result;
use slint::{ComponentHandle, Model, ModelRc, PhysicalPosition, PhysicalSize, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, OnceCell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

thread_local! {
    static APP: OnceCell<Rc<App>> = const { OnceCell::new() };
}

/// Runs `f` with the app on the interface thread, from any thread.
fn on_ui(f: impl FnOnce(&Rc<App>) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        APP.with(|a| {
            if let Some(a) = a.get() {
                f(a)
            }
        })
    });
}

struct Preview {
    ui: PreviewWindow,
    media: Media,
    path: Option<PathBuf>,
    left_ms: Cell<i64>,
    timer: Timer,
    anim: Timer,
    id: u64,
    /// Largest picture that fits, in pixels.
    max: (u32, u32),
    closed: Arc<AtomicBool>,
}

/// Shows what became of the text in an area.
struct Note {
    ui: TextNote,
    left_ms: Cell<i64>,
    timer: Timer,
}

struct Pin {
    ui: PinWindow,
    id: u64,
    media: Media,
    _anim: Timer,
}

struct Recording {
    bar: RecorderBar,
    frame: Outline,
    timer: Timer,
    ctl: Option<recorder::Control>,
}

pub struct App {
    settings: Rc<RefCell<Settings>>,
    shell: Shell,
    hotkeys: Cell<HotkeyState>,
    preview: RefCell<Option<Preview>>,
    note: RefCell<Option<Note>>,
    pins: RefCell<Vec<Pin>>,
    editors: RefCell<Vec<(u64, Rc<Editor>)>>,
    rec: RefCell<Option<Recording>>,
    delay: RefCell<Option<(RecorderBar, Timer)>>,
    settings_ui: RefCell<Option<SettingsWindow>>,
    history: RefCell<Option<(HistoryWindow, Vec<Picture>)>>,
    toast_timer: Timer,
}

/// Starts HDRSnap and blocks until the user quits.
pub fn run(background: bool, open_settings: bool) -> Result<()> {
    init_backend()?;
    let settings = Settings::load();
    let first = !settings.first_run_done;
    std::thread::spawn(settings::clean_temp);
    let shell = shell::spawn(shell_config(&settings), |e| {
        // The event loop may not run yet for the very first events; Slint queues them.
        on_ui(move |a| a.event(e));
    });
    let app = Rc::new(App {
        settings: Rc::new(RefCell::new(settings)),
        shell,
        hotkeys: Cell::new(HotkeyState::Off),
        preview: RefCell::new(None),
        note: RefCell::new(None),
        pins: Default::default(),
        editors: Default::default(),
        rec: RefCell::new(None),
        delay: RefCell::new(None),
        settings_ui: RefCell::new(None),
        history: RefCell::new(None),
        toast_timer: Timer::default(),
    });
    APP.with(|a| a.set(app.clone()).ok());
    if first {
        app.settings.borrow_mut().first_run_done = true;
        app.save_settings();
    }
    if (first && !background) || open_settings {
        app.show_settings(first);
    }
    slint::run_event_loop_until_quit()?;
    app.shell.send(Cmd::Quit);
    // Lets the tray icon disappear properly.
    std::thread::sleep(Duration::from_millis(120));
    // Close what is still open and free the graphics device while the process is still intact.
    drop(app.editors.take());
    drop(app.pins.take());
    drop(app.preview.take());
    drop(app.note.take());
    drop(app.settings_ui.take());
    drop(app.history.take());
    crate::render::release();
    Ok(())
}

fn shell_config(s: &Settings) -> shell::Config {
    shell::Config { print_screen: s.use_print_screen, knee: s.highlights.knee(), last: s.last_area, magnifier: s.magnifier }
}

/// Counts screenshots and recordings that are still being written.
static JOBS: AtomicUsize = AtomicUsize::new(0);

struct Job;

impl Job {
    fn new() -> Job {
        JOBS.fetch_add(1, Relaxed);
        Job
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        JOBS.fetch_sub(1, Relaxed);
    }
}

impl App {
    fn event(self: &Rc<Self>, e: Event) {
        match e {
            Event::Shot(img, rect) => self.shot(img, rect),
            Event::Gif { monitor, rect } => self.start_recording(monitor, rect),
            Event::Text(img, rect) => self.read_text(img, rect),
            Event::Delay { secs, media } => self.start_delay(secs, media),
            Event::StopRecording => self.stop_recording(),
            Event::ColorCopied(c) => {
                if let Err(e) = clipboard::copy_text(&c) {
                    winutil::message_box("HDRSnap", &format!("The color {c} could not be copied: {e:#}"));
                }
            }
            Event::History => self.show_history(),
            Event::Settings => self.show_settings(false),
            Event::Folder => winutil::open_folder(&self.settings.borrow().folder),
            Event::Quit => {
                let editors = self.editors.borrow().iter().any(|e| e.1.busy());
                let what = if self.rec.borrow().is_some() {
                    "A recording is running."
                } else if editors {
                    "An editor has changes that are not saved or copied yet."
                } else if JOBS.load(Relaxed) > 0 {
                    "A capture is still being saved."
                } else {
                    let _ = slint::quit_event_loop();
                    return;
                };
                std::thread::spawn(move || {
                    if winutil::ask("HDRSnap", &format!("{what} Quit anyway?")) {
                        let _ = slint::quit_event_loop();
                    }
                });
            }
            Event::Error(e) => {
                // Shown from another thread so timers keep running behind the box.
                std::thread::spawn(move || winutil::message_box("HDRSnap", &e));
            }
            Event::Hotkeys(h) => {
                self.hotkeys.set(h);
                self.refresh_settings();
            }
        }
    }

    fn save_settings(&self) {
        let s = self.settings.borrow();
        if let Err(e) = s.save() {
            eprintln!("settings: {e:#}");
        }
        self.shell.send(Cmd::Configure(shell_config(&s)));
    }

    fn remember_area(&self, rect: RectI) {
        self.settings.borrow_mut().last_area = Some(rect);
        self.save_settings();
    }

    // ---- screenshots

    fn shot(self: &Rc<Self>, img: Image8, rect: RectI) {
        self.remember_area(rect);
        let img = Arc::new(img);
        let s = self.settings.borrow().clone();
        let id = next_media_id();
        // Without a preview there would be no way to reach the picture if nothing is copied or saved.
        if s.show_preview || !(s.auto_copy || s.auto_save) {
            self.show_preview(id, Media::Image(img.clone()), rect, "Working...");
        }
        let job = Job::new();
        std::thread::spawn(move || {
            let _job = job;
            let mut status = Vec::new();
            let mut failed = false;
            let mut path = None;
            match img.encode_png() {
                Ok(png) => {
                    // Clipboard first: people paste quickly.
                    if s.auto_copy {
                        let r = clipboard::copy_image(&img, &png);
                        failed |= r.is_err();
                        status.push(r.map_or_else(|e| format!("Not copied: {e:#}"), |_| "Copied".into()));
                    }
                    if s.auto_save {
                        match s.new_file("png").and_then(|p| write_file(&p, &png).map(|_| p)) {
                            Ok(p) => {
                                status.push("Saved".into());
                                path = Some(p);
                            }
                            Err(e) => {
                                failed = true;
                                status.push(format!("Not saved: {e:#}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    failed = true;
                    status.push(format!("Could not encode the picture: {e:#}"));
                }
            }
            on_ui(move |a| a.captured(id, path, &status.join("  ·  "), failed));
        });
    }

    // ---- text

    fn read_text(self: &Rc<Self>, img: Image8, rect: RectI) {
        self.remember_area(rect);
        self.close_preview();
        let job = Job::new();
        std::thread::spawn(move || {
            let _job = job;
            crate::capture::init_thread();
            let r = ocr::read(&img).and_then(|t| {
                if !t.is_empty() {
                    clipboard::copy_text(&t)?;
                }
                Ok(t)
            });
            on_ui(move |a| match r {
                // Without this, nobody would notice that the clipboard still holds something else.
                Ok(t) if t.is_empty() => a.show_note("", "No text found. Nothing was copied.", rect),
                Ok(t) if a.settings.borrow().show_preview => {
                    let n = t.lines().count();
                    a.show_note(&t, &format!("Copied  ·  {n} {}", if n == 1 { "line" } else { "lines" }), rect);
                }
                Ok(_) => {}
                Err(e) => a.event(Event::Error(format!("The text could not be copied: {e:#}"))),
            });
        });
    }

    fn show_note(self: &Rc<Self>, text: &str, status: &str, rect: RectI) {
        self.close_preview();
        let Ok(ui) = helper(TextNote::new) else { return };
        // More does not fit, and laying out a whole page takes time.
        ui.set_text(text.lines().take(12).map(|l| l.chars().take(200).collect::<String>() + "\n").collect::<String>().trim_end().into());
        ui.set_status(status.into());
        to_corner(ui.window(), rect);
        ui.on_dismiss(|| with_app(|a| a.close_preview()));
        if ui.show().is_err() {
            return;
        }
        with_hwnd(&ui, float);
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_millis(200), || {
            with_app(|a| {
                let done = a.note.borrow().as_ref().is_some_and(|n| {
                    if !n.ui.get_hovered() {
                        n.left_ms.set(n.left_ms.get() - 200);
                    }
                    n.left_ms.get() <= 0
                });
                if done {
                    a.close_preview();
                }
            })
        });
        let left = self.settings.borrow().preview_secs as i64 * 1000;
        *self.note.borrow_mut() = Some(Note { ui, left_ms: Cell::new(left), timer });
    }

    /// Files are written; tell the preview and history about it.
    fn captured(self: &Rc<Self>, id: u64, path: Option<PathBuf>, status: &str, failed: bool) {
        let shown = self.preview.borrow().as_ref().is_some_and(|p| p.id == id);
        if failed && !shown {
            // A lost capture must never go unnoticed.
            self.event(Event::Error(format!("There was a problem with the last capture. {status}")));
        }
        if let Some(p) = self.preview.borrow_mut().as_mut().filter(|p| p.id == id) {
            p.path = path.clone();
            p.ui.set_status(if status.is_empty() { "Click to edit".into() } else { status.into() });
            p.ui.set_progress(-1.0);
            p.ui.set_ready(true);
        }
        if path.is_some() && self.history.borrow().as_ref().is_some_and(|h| h.0.window().is_visible()) {
            self.load_history();
        }
    }

    fn show_preview(self: &Rc<Self>, id: u64, media: Media, rect: RectI, status: &str) {
        self.close_preview();
        let Ok(ui) = helper(PreviewWindow::new) else { return };
        ui.set_gif(media.is_gif());
        ui.set_status(status.into());
        ui.set_ready(false);
        let k = to_corner(ui.window(), rect);
        let anim = Timer::default();
        let (tw, th) = ((280.0 * k) as u32, (140.0 * k) as u32);
        match &media {
            Media::Image(i) => {
                let (a, b) = i.fit(tw, th);
                ui.set_picture(to_slint(&i.resized(a, b)));
            }
            Media::Gif(f) => {
                // The first picture for now; `play_preview` follows once the file is written.
                let i = f.get(0);
                let (a, b) = i.fit(tw, th);
                ui.set_picture(to_slint(&i.resized(a, b)));
            }
        }
        ui.on_edit(|| with_app(|a| a.preview_edit()));
        ui.on_save(|| with_app(|a| a.preview_save()));
        ui.on_pin(|| with_app(|a| a.preview_pin()));
        ui.on_dismiss(|| with_app(|a| a.close_preview()));
        if ui.show().is_err() {
            return;
        }
        with_hwnd(&ui, float);
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, Duration::from_millis(200), || {
            with_app(|a| {
                let done = a.preview.borrow().as_ref().is_some_and(|p| {
                    // Waits while the pointer is on it or work is still going on.
                    if !p.ui.get_hovered() && p.ui.get_ready() {
                        p.left_ms.set(p.left_ms.get() - 200);
                    }
                    p.left_ms.get() <= 0
                });
                if done {
                    a.close_preview();
                }
            })
        });
        let left = self.settings.borrow().preview_secs as i64 * 1000;
        *self.preview.borrow_mut() = Some(Preview { ui, media, path: None, left_ms: Cell::new(left), timer, anim, id, max: (tw, th), closed: Default::default() });
    }

    fn close_preview(&self) {
        // Taken out first: hiding a window can call back into the app.
        let p = self.preview.borrow_mut().take();
        if let Some(p) = p {
            p.closed.store(true, Relaxed);
            p.timer.stop();
            p.anim.stop();
            let _ = p.ui.hide();
        }
        let n = self.note.borrow_mut().take();
        if let Some(n) = n {
            n.timer.stop();
            let _ = n.ui.hide();
            // Its own callback may still be running.
            Timer::single_shot(Duration::from_millis(50), move || drop(n));
        }
    }

    /// Animates the preview from a small copy, which is made on another thread.
    fn play_preview(&self, id: u64) {
        let slot = self.preview.borrow();
        let Some(p) = slot.as_ref().filter(|p| p.id == id) else { return };
        let Media::Gif(f) = &p.media else { return };
        let (f, closed, max) = (f.clone(), p.closed.clone(), p.max);
        std::thread::spawn(move || {
            if let Some(small) = f.miniature(max.0, max.1, || closed.load(Relaxed)) {
                on_ui(move |a| {
                    if let Some(p) = a.preview.borrow().as_ref().filter(|p| p.id == id) {
                        animate(&p.anim, Arc::new(small), max, p.ui.as_weak(), |ui, img| ui.set_picture(img));
                    }
                });
            }
        });
    }

    fn preview_edit(self: &Rc<Self>) {
        let Some((m, p)) = self.preview.borrow().as_ref().map(|p| (p.media.clone(), p.path.clone())) else { return };
        self.close_preview();
        self.open_editor(m, p);
    }

    fn preview_pin(self: &Rc<Self>) {
        let Some((m, r)) = self.preview.borrow().as_ref().map(|p| (p.media.clone(), self.settings.borrow().last_area)) else { return };
        self.close_preview();
        self.pin(m, r);
    }

    fn preview_save(self: &Rc<Self>) {
        let Some((m, path)) = self.preview.borrow().as_ref().map(|p| (p.media.clone(), p.path.clone())) else { return };
        let folder = self.settings.borrow().folder.clone();
        let r = match (&path, &m) {
            (Some(p), _) if p.starts_with(&folder) => Ok(p.clone()),
            (_, Media::Image(i)) => self.settings.borrow().new_file("png").and_then(|p| i.save_png(&p).map(|_| p)),
            (Some(tmp), Media::Gif(_)) => {
                self.settings.borrow().new_file("gif").and_then(|p| std::fs::copy(tmp, &p).map(|_| p).map_err(Into::into))
            }
            (None, Media::Gif(_)) => Err(anyhow::anyhow!("the GIF is not ready yet")),
        };
        if let Some(p) = self.preview.borrow_mut().as_mut() {
            match r {
                Ok(f) => {
                    p.ui.set_status(format!("Saved as {}", file_name(&f)).into());
                    p.path = Some(f);
                }
                Err(e) => p.ui.set_status(format!("Not saved: {e:#}").into()),
            }
            p.left_ms.set(p.left_ms.get().max(3000));
        }
    }

    // ---- editor and pins

    fn open_editor(self: &Rc<Self>, media: Media, path: Option<PathBuf>) {
        let ed = match Editor::new(media, path, self.settings.clone()) {
            Ok(e) => e,
            Err(e) => return self.event(Event::Error(format!("The editor could not open: {e:#}"))),
        };
        let id = next_media_id();
        *ed.on_pin.borrow_mut() = Some(Box::new(|m| with_app(|a| a.pin(m, None))));
        *ed.on_close.borrow_mut() = Some(Box::new(move || {
            // Dropped a little later, after the window finished closing.
            Timer::single_shot(Duration::from_millis(50), move || with_app(|a| a.editors.borrow_mut().retain(|e| e.0 != id)));
        }));
        if let Err(e) = ed.show() {
            return self.event(Event::Error(format!("The editor could not open: {e:#}")));
        }
        self.editors.borrow_mut().push((id, ed));
    }

    fn open_file(self: &Rc<Self>, p: PathBuf) {
        // Decoding a long GIF takes a moment, so do it elsewhere.
        std::thread::spawn(move || {
            let r = Media::load(&p);
            on_ui(move |a| match r {
                Ok(m) => a.open_editor(m, Some(p)),
                Err(e) => a.event(Event::Error(format!("{} could not be opened: {e:#}", file_name(&p)))),
            });
        });
    }

    fn pin(self: &Rc<Self>, media: Media, at: Option<RectI>) {
        let Ok(ui) = helper(PinWindow::new) else { return };
        let id = next_media_id();
        let (w, h) = media.size();
        let center = at.map_or_else(winutil::cursor_pos, |r| ((r.l + r.r) / 2, (r.t + r.b) / 2));
        let (area, _) = winutil::work_area(center.0, center.1);
        let fit = (area.w() as f32 * 0.8 / w as f32).min(area.h() as f32 * 0.8 / h as f32).min(1.0);
        let size = PhysicalSize::new((w as f32 * fit) as u32, (h as f32 * fit) as u32);
        let pos = match at {
            // A pin lands exactly where the picture was taken.
            Some(r) if fit == 1.0 && (r.w() as u32, r.h() as u32) == (w, h) => PhysicalPosition::new(r.l, r.t),
            _ => PhysicalPosition::new(area.l + (area.w() - size.width as i32) / 2, area.t + (area.h() - size.height as i32) / 2),
        };
        let anim = Timer::default();
        match &media {
            Media::Image(i) => ui.set_picture(to_slint(i)),
            Media::Gif(f) => animate(&anim, f.clone(), (f.w, f.h), ui.as_weak(), |ui, img| ui.set_picture(img)),
        }
        ui.window().set_size(size);
        ui.window().set_position(pos);
        ui.on_close_pin(move || with_app(|a| a.unpin(id)));
        ui.on_edit(move || {
            with_app(|a| {
                let m = a.pins.borrow().iter().find(|p| p.id == id).map(|p| p.media.clone());
                if let Some(m) = m {
                    a.unpin(id);
                    a.open_editor(m, None);
                }
            })
        });
        let copy = move || with_app(|a| a.copy_pin(id));
        ui.on_copy(copy);
        ui.on_key(move |t, ctrl| {
            if ctrl && t.eq_ignore_ascii_case("c") {
                copy();
            } else if t == SharedString::from(slint::platform::Key::Escape) {
                with_app(|a| a.unpin(id));
            } else {
                return false;
            }
            true
        });
        // Follows the global pointer: positions relative to a moving window would jitter.
        let grab = Rc::new(Cell::new((0, 0)));
        let (g, weak) = (grab.clone(), ui.as_weak());
        ui.on_drag_start(move || {
            if let Some(ui) = weak.upgrade() {
                let (c, p) = (winutil::cursor_pos(), ui.window().position());
                g.set((c.0 - p.x, c.1 - p.y));
            }
        });
        let weak = ui.as_weak();
        ui.on_drag(move || {
            if let Some(ui) = weak.upgrade() {
                let (c, g) = (winutil::cursor_pos(), grab.get());
                ui.window().set_position(PhysicalPosition::new(c.0 - g.0, c.1 - g.1));
            }
        });
        let weak = ui.as_weak();
        ui.on_wheel(move |d, ctrl| {
            let Some(ui) = weak.upgrade() else { return };
            if ctrl {
                ui.set_fade((ui.get_fade() + if d > 0.0 { 0.1 } else { -0.1 }).clamp(0.2, 1.0));
                return;
            }
            let (old, pos, c) = (ui.window().size(), ui.window().position(), winutil::cursor_pos());
            let f = if d > 0.0 { 1.1 } else { 1.0 / 1.1 };
            let nw = (old.width as f32 * f).clamp(40.0, 8000.0);
            let nh = nw * h as f32 / w as f32;
            if nh < 24.0 || nh > 8000.0 {
                return;
            }
            // Keep the point under the pointer in place.
            let k = nw / old.width as f32;
            ui.window().set_size(PhysicalSize::new(nw.round() as u32, nh.round() as u32));
            ui.window().set_position(PhysicalPosition::new(
                c.0 - ((c.0 - pos.x) as f32 * k).round() as i32,
                c.1 - ((c.1 - pos.y) as f32 * k).round() as i32,
            ));
        });
        if ui.show().is_ok() {
            with_hwnd(&ui, |h| winutil::make_tool_window(h, false));
            self.pins.borrow_mut().push(Pin { ui, id, media, _anim: anim });
        }
    }

    fn unpin(&self, id: u64) {
        let gone = {
            let mut pins = self.pins.borrow_mut();
            pins.iter().position(|p| p.id == id).map(|i| pins.remove(i))
        };
        if let Some(p) = gone {
            let _ = p.ui.hide();
            // The pin's own callback may still be running.
            Timer::single_shot(Duration::from_millis(50), move || drop(p));
        }
    }

    fn copy_pin(&self, id: u64) {
        let m = self.pins.borrow().iter().find(|p| p.id == id).map(|p| p.media.clone());
        if let Some(m) = m {
            std::thread::spawn(move || {
                let r = match &m {
                    Media::Image(i) => i.encode_png().and_then(|p| clipboard::copy_image(i, &p)),
                    Media::Gif(f) => {
                        let p = settings::temp_file("gif");
                        export::gif(f, next_media_id(), &Content::default(), 1.0, 1.0, &p, |_| true).and_then(|_| clipboard::copy_file(&p))
                    }
                };
                if let Err(e) = r {
                    on_ui(move |a| a.event(Event::Error(format!("Could not copy: {e:#}"))));
                }
            });
        }
    }

    // ---- recording

    fn start_delay(self: &Rc<Self>, secs: u32, media: Kind) {
        let (x, y) = winutil::cursor_pos();
        let (area, k) = winutil::work_area(x, y);
        let Some(bar) = self.make_bar((area.l + area.r) / 2, area.t + (24.0 * k) as i32, k) else { return };
        bar.set_note("Capturing in ".into());
        bar.on_cancel(|| {
            with_app(|a| {
                let d = a.delay.borrow_mut().take();
                if let Some((bar, t)) = d {
                    t.stop();
                    let _ = bar.hide();
                }
            })
        });
        let timer = Timer::default();
        count_down(&timer, &bar, secs, move || {
            with_app(|a| {
                let d = a.delay.borrow_mut().take();
                if let Some((bar, _)) = d {
                    let _ = bar.hide();
                    a.shell.send(Cmd::Open(media));
                }
            })
        });
        if let Some((old, t)) = self.delay.borrow_mut().replace((bar, timer)) {
            t.stop();
            let _ = old.hide();
        }
    }

    /// A small bar centred at x with its top at y.
    fn make_bar(&self, x: i32, y: i32, k: f32) -> Option<RecorderBar> {
        let bar = helper(RecorderBar::new).ok()?;
        bar.window().set_position(PhysicalPosition::new(x - (134.0 * k) as i32, y));
        bar.show().ok()?;
        with_hwnd(&bar, float);
        Some(bar)
    }

    fn start_recording(self: &Rc<Self>, monitor: String, rect: RectI) {
        if self.rec.borrow().is_some() {
            return;
        }
        self.remember_area(rect);
        self.close_preview();
        self.shell.recording.store(true, Relaxed);
        let (area, k) = winutil::work_area((rect.l + rect.r) / 2, (rect.t + rect.b) / 2);
        let (h, gap) = ((48.0 * k) as i32, (10.0 * k) as i32);
        // Below the area, else above it, else inside. The bar never shows up in the recording.
        let y = if rect.b + gap + h <= area.b {
            rect.b + gap
        } else if rect.t - gap - h >= area.t {
            rect.t - gap - h
        } else {
            area.b - h - gap
        };
        let half = (134.0 * k) as i32;
        let x = ((rect.l + rect.r) / 2).clamp(area.l + half, (area.r - half).max(area.l + half));
        let Some(bar) = self.make_bar(x, y, k) else {
            self.shell.recording.store(false, Relaxed);
            return self.event(Event::Error("The recording controls could not open.".into()));
        };
        bar.set_note("Recording in ".into());
        bar.on_stop(|| with_app(|a| a.stop_recording()));
        bar.on_cancel(|| with_app(|a| a.cancel_recording()));
        let timer = Timer::default();
        let secs = self.settings.borrow().gif_countdown;
        let go = move || with_app(|a| a.record_now(monitor.clone(), rect));
        let rec = Recording { frame: Outline::new(rect, (2.0 * k).max(2.0) as i32), timer, bar, ctl: None };
        if secs > 0 {
            count_down(&rec.timer, &rec.bar, secs, go);
            *self.rec.borrow_mut() = Some(rec);
        } else {
            *self.rec.borrow_mut() = Some(rec);
            go();
        }
    }

    fn record_now(self: &Rc<Self>, monitor: String, rect: RectI) {
        let s = self.settings.borrow().clone();
        let mut slot = self.rec.borrow_mut();
        let Some(r) = slot.as_mut() else { return };
        let cfg = recorder::Config {
            monitor,
            rect,
            fps: s.gif_fps,
            max_secs: s.gif_max_secs,
            cursor: s.gif_cursor,
            knee: s.highlights.knee(),
        };
        r.bar.set_countdown(0);
        let ctl = recorder::start(cfg, move |res| on_ui(move |a| a.recorded(res, rect)));
        r.ctl = Some(ctl.clone());
        let weak = r.bar.as_weak();
        r.timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            if let Some(b) = weak.upgrade() {
                let t = ctl.elapsed_ms() / 100;
                b.set_time(format!("{}:{:02}.{}", t / 600, t / 10 % 60, t % 10).into());
            }
        });
    }

    fn stop_recording(self: &Rc<Self>) {
        let running = self.rec.borrow().as_ref().map(|r| r.ctl.clone());
        match running {
            Some(Some(c)) => c.stop(),
            Some(None) => self.end_recording(), // Still counting down.
            None => self.shell.recording.store(false, Relaxed),
        }
    }

    fn cancel_recording(self: &Rc<Self>) {
        let running = self.rec.borrow().as_ref().and_then(|r| r.ctl.clone());
        match running {
            Some(c) => c.cancel(),
            None => self.end_recording(),
        }
    }

    fn end_recording(&self) {
        self.shell.recording.store(false, Relaxed);
        let r = self.rec.borrow_mut().take();
        if let Some(r) = r {
            r.timer.stop();
            let _ = r.bar.hide();
            drop(r.frame);
            let bar = r.bar;
            Timer::single_shot(Duration::from_millis(50), move || drop(bar));
        }
    }

    fn recorded(self: &Rc<Self>, res: Result<Option<Frames>>, rect: RectI) {
        self.end_recording();
        let frames = match res {
            Ok(Some(f)) => Arc::new(f),
            Ok(None) => return,
            Err(e) => return self.event(Event::Error(format!("The recording failed: {e:#}"))),
        };
        let s = self.settings.borrow().clone();
        let id = next_media_id();
        // Without a preview there would be no way to reach the recording if nothing is copied or saved.
        if s.show_preview || !(s.auto_copy || s.auto_save) {
            self.show_preview(id, Media::Gif(frames.clone()), rect, "Creating GIF...");
            if let Some(p) = self.preview.borrow().as_ref() {
                p.ui.set_progress(0.0);
            }
        }
        let job = Job::new();
        std::thread::spawn(move || {
            let _job = job;
            let mut failed = false;
            let path = if s.auto_save { s.new_file("gif") } else { Ok(settings::temp_file("gif")) };
            let mut last = Instant::now();
            let r = path.and_then(|p| {
                export::gif(&frames, id, &Content::default(), 1.0, 1.0, &p, |v| {
                    if last.elapsed() > Duration::from_millis(60) {
                        last = Instant::now();
                        on_ui(move |a| {
                            if let Some(p) = a.preview.borrow().as_ref().filter(|p| p.id == id) {
                                p.ui.set_progress(v);
                            }
                        });
                    }
                    true
                })?;
                Ok(p)
            });
            let mut status = Vec::new();
            let path = match r {
                Ok(p) => {
                    if s.auto_copy {
                        let r = clipboard::copy_file(&p);
                        failed |= r.is_err();
                        status.push(r.map_or_else(|e| format!("Not copied: {e:#}"), |_| "Copied".into()));
                    }
                    if s.auto_save {
                        status.push("Saved".into());
                    }
                    if let Ok(m) = p.metadata() {
                        status.push(size_text(m.len()));
                    }
                    Some(p)
                }
                Err(e) => {
                    failed = true;
                    status.push(format!("Not created: {e:#}"));
                    None
                }
            };
            on_ui(move |a| {
                a.captured(id, path, &status.join("  ·  "), failed);
                a.play_preview(id);
            });
        });
    }

    // ---- settings

    fn show_settings(self: &Rc<Self>, welcome: bool) {
        if self.settings_ui.borrow().is_none() {
            let Ok(ui) = SettingsWindow::new() else { return };
            ui.set_version(env!("CARGO_PKG_VERSION").into());
            ui.on_changed_any(|| with_app(|a| a.read_settings()));
            ui.on_set_autostart(|v| {
                with_app(|a| {
                    if let Err(e) = settings::set_autostart(v) {
                        a.event(Event::Error(format!("Windows refused the change: {e:#}")));
                    }
                    a.refresh_settings();
                })
            });
            ui.on_set_snipping(|v| {
                with_app(|a| {
                    let r = settings::set_snipping_disabled(&mut a.settings.borrow_mut(), v);
                    if let Err(e) = r {
                        a.event(Event::Error(format!("Windows refused the change: {e:#}")));
                    }
                    a.refresh_settings();
                })
            });
            ui.on_tool_toggled(|i, on| {
                with_app(|a| {
                    a.settings.borrow_mut().show_tool(TOOLS[i.clamp(0, 12) as usize], on);
                    a.save_settings();
                    for (_, ed) in a.editors.borrow().iter() {
                        ed.tools_changed();
                    }
                })
            });
            ui.on_open_folder(|| with_app(|a| winutil::open_folder(&a.settings.borrow().folder)));
            ui.on_open_history(|| with_app(|a| a.show_history()));
            ui.on_pick_folder(|| {
                with_app(|a| {
                    let owner = a.settings_ui.borrow().as_ref().and_then(|u| hwnd(u.window()));
                    winutil::dialog(owner, winutil::folder_dialog, |p| {
                        on_ui(move |a| {
                            a.settings.borrow_mut().folder = p;
                            a.save_settings();
                            a.refresh_settings();
                        })
                    });
                })
            });
            *self.settings_ui.borrow_mut() = Some(ui);
        }
        if let Some(ui) = self.settings_ui.borrow().as_ref() {
            ui.set_welcome(welcome);
            let _ = ui.show();
            with_hwnd(ui, |h| {
                winutil::dark_caption(h, CAPTION);
                bring_to_front(h);
            });
        }
        self.refresh_settings();
    }

    fn refresh_settings(&self) {
        let slot = self.settings_ui.borrow();
        let Some(ui) = slot.as_ref() else { return };
        let s = self.settings.borrow();
        let near = |list: &[u32], v: u32| list.iter().enumerate().min_by_key(|(_, x)| x.abs_diff(v)).map_or(0, |(i, _)| i as i32);
        ui.set_print_screen(s.use_print_screen);
        ui.set_snipping_off(settings::snipping_disabled());
        ui.set_autostart(settings::autostart());
        ui.set_auto_copy(s.auto_copy);
        ui.set_auto_save(s.auto_save);
        ui.set_show_preview(s.show_preview);
        ui.set_magnifier(s.magnifier as i32);
        ui.set_tools_hidden(hidden_tools(&s));
        ui.set_highlights(s.highlights as i32);
        ui.set_fps(near(&FPS, s.gif_fps));
        ui.set_max_len(near(&LENGTHS, s.gif_max_secs));
        ui.set_countdown(near(&COUNTDOWNS, s.gif_countdown));
        ui.set_cursor(s.gif_cursor);
        ui.set_folder(s.folder.to_string_lossy().as_ref().into());
        ui.set_hotkey_status(
            match self.hotkeys.get() {
                HotkeyState::Active => "Working. Print Screen: screenshot, Ctrl+Print Screen: GIF, Shift+Print Screen: last area again.",
                HotkeyState::HotkeyOnly => "Partly working. If Snipping Tool still opens, turn off its shortcut below.",
                HotkeyState::Failed => "Not working: Windows did not let HDRSnap listen for the key.",
                HotkeyState::Off => "Off. You can still capture from the icon next to the clock.",
            }
            .into(),
        );
        ui.set_screens(screens_text().into());
    }

    fn read_settings(&self) {
        {
            let slot = self.settings_ui.borrow();
            let Some(ui) = slot.as_ref() else { return };
            let mut s = self.settings.borrow_mut();
            let at = |list: &[u32], i: i32| list[(i.max(0) as usize).min(list.len() - 1)];
            s.use_print_screen = ui.get_print_screen();
            s.auto_copy = ui.get_auto_copy();
            s.auto_save = ui.get_auto_save();
            s.show_preview = ui.get_show_preview();
            s.magnifier = [Magnifier::Always, Magnifier::WithCtrl, Magnifier::Never][ui.get_magnifier().clamp(0, 2) as usize];
            s.highlights = [Highlights::Crisp, Highlights::Balanced, Highlights::Detail][ui.get_highlights().clamp(0, 2) as usize];
            s.gif_fps = at(&FPS, ui.get_fps());
            s.gif_max_secs = at(&LENGTHS, ui.get_max_len());
            s.gif_countdown = at(&COUNTDOWNS, ui.get_countdown());
            s.gif_cursor = ui.get_cursor();
        }
        self.save_settings();
    }

    // ---- history

    fn show_history(self: &Rc<Self>) {
        if self.history.borrow().is_none() {
            let Ok(ui) = HistoryWindow::new() else { return };
            let file = |i: i32| APP.with(|a| a.get()?.history.borrow().as_ref()?.1.get(i as usize).map(|f| f.0.clone()));
            ui.on_open(move |i| {
                if let Some(p) = file(i) {
                    with_app(|a| a.open_file(p));
                }
            });
            ui.on_copy(move |i| {
                if let Some(p) = file(i) {
                    std::thread::spawn(move || {
                        let r = if is_gif(&p) {
                            clipboard::copy_file(&p)
                        } else {
                            Image8::load_png(&p).and_then(|img| clipboard::copy_image(&img, &std::fs::read(&p)?))
                        };
                        on_ui(move |a| a.history_toast(&r.map_or_else(|e| format!("Could not copy: {e:#}"), |_| "Copied".into())));
                    });
                }
            });
            ui.on_pin(move |i| {
                if let Some(p) = file(i) {
                    std::thread::spawn(move || {
                        let r = Media::load(&p);
                        on_ui(move |a| match r {
                            Ok(m) => a.pin(m, None),
                            Err(e) => a.history_toast(&format!("Could not open: {e:#}")),
                        });
                    });
                }
            });
            ui.on_reveal(move |i| {
                if let Some(p) = file(i) {
                    winutil::reveal(&p);
                }
            });
            ui.on_remove(move |i| {
                if let Some(p) = file(i) {
                    let ok = winutil::recycle(&p);
                    with_app(|a| {
                        a.history_toast(if ok { "Moved to the recycle bin" } else { "Could not delete the file" });
                        a.load_history();
                    });
                }
            });
            ui.on_open_folder(|| with_app(|a| winutil::open_folder(&a.settings.borrow().folder)));
            *self.history.borrow_mut() = Some((ui, Vec::new()));
        }
        self.load_history();
        if let Some((ui, _)) = self.history.borrow().as_ref() {
            let _ = ui.show();
            with_hwnd(ui, |h| {
                winutil::dark_caption(h, CAPTION);
                bring_to_front(h);
            });
        }
    }

    fn history_toast(self: &Rc<Self>, t: &str) {
        if let Some((ui, _)) = self.history.borrow().as_ref() {
            ui.set_toast(t.into());
        }
        self.toast_timer.start(TimerMode::SingleShot, Duration::from_millis(2200), || {
            with_app(|a| {
                if let Some((ui, _)) = a.history.borrow().as_ref() {
                    ui.set_toast("".into());
                }
            })
        });
    }

    fn load_history(self: &Rc<Self>) {
        let files = list_pictures(&self.settings.borrow().folder, 200);
        let mut slot = self.history.borrow_mut();
        let Some((ui, paths)) = slot.as_mut() else { return };
        // Keep thumbnails that are already there, so refreshing does not flicker.
        let old: Vec<(Picture, Shot)> = paths.iter().cloned().zip(ui.get_shots().iter()).collect();
        let shots: Vec<Shot> = files
            .iter()
            .map(|f| {
                // Same file, size and time, so the thumbnail still fits. The age text is always new.
                let same = old.iter().find(|(o, s)| o == f && s.loaded).map(|(_, s)| s.thumb.clone());
                Shot {
                    name: file_name(&f.0).into(),
                    detail: format!("{}  ·  {}", when_text(f.2), size_text(f.1)).into(),
                    gif: is_gif(&f.0),
                    loaded: same.is_some(),
                    thumb: same.unwrap_or_default(),
                }
            })
            .collect();
        let todo: Vec<PathBuf> = files.iter().zip(&shots).filter(|(_, s)| !s.loaded).map(|(f, _)| f.0.clone()).collect();
        *paths = files;
        ui.set_shots(ModelRc::new(VecModel::from(shots)));
        drop(slot);
        std::thread::spawn(move || {
            use rayon::prelude::*;
            // A few at a time keeps memory low with large screenshots.
            for part in todo.chunks(4) {
                part.par_iter().for_each(|p| {
                    if let Ok(t) = thumbnail(p, 440, 236) {
                        let p = p.clone();
                        on_ui(move |a| a.set_thumb(&p, &t));
                    }
                });
            }
        });
    }

    fn set_thumb(&self, p: &Path, t: &Image8) {
        if let Some((ui, paths)) = self.history.borrow().as_ref()
            && let Some(i) = paths.iter().position(|x| x.0 == p)
        {
            let m = ui.get_shots();
            if let Some(mut s) = m.row_data(i) {
                s.thumb = to_slint(t);
                s.loaded = true;
                m.set_row_data(i, s);
            }
        }
    }
}

const FPS: [u32; 6] = [10, 15, 20, 25, 33, 50];
const LENGTHS: [u32; 5] = [15, 30, 60, 120, 300];
const COUNTDOWNS: [u32; 4] = [0, 1, 3, 5];

fn with_app(f: impl FnOnce(&Rc<App>)) {
    let app = APP.with(|a| a.get().cloned());
    if let Some(a) = app {
        f(&a)
    }
}

/// Puts a preview into the lower right corner of the screen with the captured area. Returns the scaling there.
fn to_corner(w: &slint::Window, rect: RectI) -> f32 {
    let (area, k) = winutil::work_area((rect.l + rect.r) / 2, (rect.t + rect.b) / 2);
    let px = |v: f32| (v * k) as i32;
    w.set_position(PhysicalPosition::new(area.r - px(300.0) - px(16.0), area.b - px(226.0) - px(16.0)));
    k
}

/// For windows next to the work of the user: no focus, and not in the next screenshot.
fn float(h: HWND) {
    winutil::make_tool_window(h, true);
    winutil::round_corners(h);
    winutil::exclude_from_capture(h);
}

fn count_down(t: &Timer, bar: &RecorderBar, secs: u32, done: impl Fn() + 'static) {
    let done = Rc::new(done);
    bar.set_countdown(secs as i32);
    let weak = bar.as_weak();
    let left = Cell::new(secs as i32);
    t.start(TimerMode::Repeated, Duration::from_secs(1), move || {
        left.set(left.get() - 1);
        if left.get() > 0 {
            if let Some(b) = weak.upgrade() {
                b.set_countdown(left.get());
            }
        } else if left.get() == 0 {
            // Later, because `done` restarts or drops the very timer that is running right now.
            let done = done.clone();
            Timer::single_shot(Duration::ZERO, move || done());
        }
    });
}

/// Plays a recording in a small window.
fn animate<T: ComponentHandle + 'static>(t: &Timer, f: Arc<Frames>, max: (u32, u32), ui: slint::Weak<T>, set: impl Fn(&T, slint::Image) + 'static) {
    let start = Instant::now();
    let total = f.duration_ms().max(1) as u128;
    let shown = Cell::new(usize::MAX);
    let step = move || {
        let i = f.at((start.elapsed().as_millis() % total) as u32);
        if shown.replace(i) != i
            && let Some(ui) = ui.upgrade()
        {
            let img = f.get(i);
            let (w, h) = img.fit(max.0, max.1);
            set(&ui, to_slint(&img.resized(w, h)));
        }
    };
    step();
    t.start(TimerMode::Repeated, Duration::from_millis(33), step);
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

fn is_gif(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"))
}

fn size_text(n: u64) -> String {
    if n >= 1 << 20 { format!("{:.1} MB", n as f64 / 1048576.0) } else { format!("{} KB", n.div_ceil(1024)) }
}

fn when_text(t: std::time::SystemTime) -> String {
    let s = t.elapsed().map(|d| d.as_secs()).unwrap_or(0);
    let plural = |n: u64, u: &str| format!("{n} {u}{} ago", if n == 1 { "" } else { "s" });
    match s {
        0..60 => "just now".into(),
        60..3600 => plural(s / 60, "minute"),
        3600..86400 => plural(s / 3600, "hour"),
        _ => plural(s / 86400, "day"),
    }
}

/// Path, size and time of the last change.
type Picture = (PathBuf, u64, std::time::SystemTime);

/// Newest first.
fn list_pictures(dir: &Path, max: usize) -> Vec<Picture> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let ext = p.extension()?.to_str()?.to_ascii_lowercase();
            let m = e.metadata().ok()?;
            (m.is_file() && matches!(ext.as_str(), "png" | "gif")).then_some((p, m.len(), m.modified().ok()?))
        })
        .collect();
    v.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
    v.truncate(max);
    v
}

fn thumbnail(p: &Path, w: u32, h: u32) -> Result<Image8> {
    let img = if is_gif(p) { crate::gifio::first_frame(p)? } else { Image8::load_png(p)? };
    let (a, b) = img.fit(w, h);
    Ok(img.resized(a, b))
}

fn screens_text() -> String {
    let Ok(m) = crate::capture::Capturer::new().monitors() else { return "No screen information available".into() };
    m.iter()
        .enumerate()
        .map(|(i, m)| {
            let kind = if m.hdr { format!("HDR, normal white {:.0} nits, peak {:.0} nits", m.white * 80.0, m.max_nits) } else { "SDR".into() };
            format!("Screen {}: {} × {}, {kind}", i + 1, m.rect.w(), m.rect.h())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A thin red frame around the recorded area. Clicks go through it.
struct Outline(HWND);

impl Outline {
    fn new(r: RectI, t: i32) -> Outline {
        unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        let o = r.inflate(t);
        unsafe {
            let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).ok();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(proc),
                hInstance: inst.unwrap_or_default(),
                lpszClassName: w!("HDRSnapOutline"),
                hbrBackground: CreateSolidBrush(COLORREF(0x005c5cff)),
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                let _ = DeleteObject(wc.hbrBackground.into()); // Already registered earlier.
            }
            let h = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                w!("HDRSnapOutline"),
                w!("HDRSnap recording area"),
                WS_POPUP,
                o.l,
                o.t,
                o.w(),
                o.h(),
                None,
                None,
                inst,
                None,
            )
            .unwrap_or_default();
            if !h.is_invalid() {
                let _ = SetLayeredWindowAttributes(h, COLORREF(0), 255, LWA_ALPHA);
                let outer = CreateRectRgn(0, 0, o.w(), o.h());
                let inner = CreateRectRgn(t, t, o.w() - t, o.h() - t);
                CombineRgn(Some(outer), Some(outer), Some(inner), RGN_DIFF);
                let _ = DeleteObject(inner.into());
                SetWindowRgn(h, Some(outer), true); // Windows owns the region from here on.
                winutil::exclude_from_capture(h);
                let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            }
            Outline(h)
        }
    }
}

impl Drop for Outline {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }
}
