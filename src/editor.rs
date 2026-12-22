//! The editor window: connects the interface with the document and renderer.

use crate::annotate::*;
use crate::clipboard;
use crate::export;
use crate::frames::Frames;
use crate::image8::{Image8, write_file};
use crate::render::{Extras, View, text_ink, with_renderer};
use crate::settings::{Settings, free_name, temp_file};
use crate::ui::*;
use crate::winutil;
use anyhow::Result;
use slint::{Color, ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub enum Media {
    Image(Arc<Image8>),
    Gif(Arc<Frames>),
}

impl Media {
    pub fn size(&self) -> (u32, u32) {
        match self {
            Media::Image(i) => (i.w, i.h),
            Media::Gif(f) => (f.w, f.h),
        }
    }
    pub fn is_gif(&self) -> bool {
        matches!(self, Media::Gif(_))
    }
    pub fn load(p: &Path) -> Result<Media> {
        let gif = p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"));
        Ok(if gif { Media::Gif(Arc::new(crate::gifio::load(p)?)) } else { Media::Image(Arc::new(Image8::load_png(p)?)) })
    }
}

/// Unique numbers for the renderer's caches, with room for one million frames each.
pub fn next_media_id() -> u64 {
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Relaxed) << 20
}

const PALETTE: [[u8; 3]; 8] = [
    [255, 59, 72],
    [255, 149, 0],
    [255, 214, 10],
    [48, 209, 88],
    [59, 130, 246],
    [175, 82, 222],
    [255, 255, 255],
    [20, 21, 25],
];

/// In the order of `Tools.all` in theme.slint.
pub const TOOLS: [Tool; 13] = [
    Tool::Select,
    Tool::Arrow,
    Tool::Line,
    Tool::Box,
    Tool::Ellipse,
    Tool::Pen,
    Tool::Marker,
    Tool::Text,
    Tool::Step,
    Tool::Blur,
    Tool::Pixelate,
    Tool::Redact,
    Tool::Crop,
];
const TOOL_KEYS: &str = "valbephtnuxrc";
const SPEEDS: [f64; 4] = [0.5, 1.0, 1.5, 2.0];
const SCALES: [f32; 3] = [1.0, 0.75, 0.5];

/// A left click, kept to recognize double clicks.
#[derive(Clone, Copy)]
struct Press {
    at: Pt,
    when: Instant,
    /// Content revision before the first of the two clicks.
    rev: u64,
    second: bool,
}

struct State {
    doc: Document,
    media: Media,
    media_id: u64,
    zoom: f32,
    /// Position of the image's top left corner on the canvas, in physical pixels.
    pan: Pt,
    fit: bool,
    panning: Option<Pt>,
    typing: Option<u64>,
    /// Ignore mouse input until the button is released, after a click that only ended text input.
    swallow: bool,
    click: Option<Press>,
    time_ms: u32,
    playing: bool,
    last_tick: Instant,
    frame: Option<(usize, Image8)>,
    original: Option<PathBuf>,
    output: Option<PathBuf>,
    /// Revision, speed, scale and file of the last finished GIF, so copying twice does not encode twice.
    exported: Option<(u64, usize, usize, PathBuf)>,
    /// What was last saved or copied. Closing asks when the document differs from it.
    done: Content,
}

pub struct Editor {
    pub ui: EditorWindow,
    id: u64,
    st: RefCell<State>,
    settings: Rc<RefCell<Settings>>,
    redraw_pending: Cell<bool>,
    play_timer: Timer,
    toast_timer: Timer,
    cancel: RefCell<Arc<AtomicBool>>,
    /// Close the window once the save that is running has worked.
    close_after: Cell<bool>,
    pub on_pin: RefCell<Option<Box<dyn Fn(Media)>>>,
    pub on_close: RefCell<Option<Box<dyn Fn()>>>,
}

#[derive(Clone, Copy, PartialEq)]
enum After {
    Save,
    Copy,
    Pin,
}

impl Editor {
    pub fn new(media: Media, path: Option<PathBuf>, settings: Rc<RefCell<Settings>>) -> Result<Rc<Editor>> {
        let ui = EditorWindow::new()?;
        let (w, h) = media.size();
        let mut doc = Document::new(w, h).with_outline(settings.borrow().text_outline);
        // Start with the first drawing tool that is not switched off.
        doc.set_tool(TOOLS[1..].iter().copied().find(|t| settings.borrow().shows_tool(*t)).unwrap_or(Tool::Select));
        ui.set_is_gif(media.is_gif());
        ui.set_palette(ModelRc::new(VecModel::from_iter(PALETTE.map(|c| Color::from_rgb_u8(c[0], c[1], c[2])))));
        let ed = Rc::new(Editor {
            ui,
            id: next_media_id(),
            st: RefCell::new(State {
                doc,
                media,
                media_id: next_media_id(),
                zoom: 1.0,
                pan: (0.0, 0.0),
                fit: true,
                panning: None,
                typing: None,
                click: None,
                swallow: false,
                time_ms: 0,
                playing: false,
                last_tick: Instant::now(),
                frame: None,
                original: path,
                output: None,
                exported: None,
                done: Content::default(),
            }),
            settings,
            redraw_pending: Cell::new(false),
            play_timer: Timer::default(),
            toast_timer: Timer::default(),
            cancel: RefCell::new(Arc::new(AtomicBool::new(false))),
            close_after: Cell::new(false),
            on_pin: RefCell::new(None),
            on_close: RefCell::new(None),
        });
        ed.connect();
        ed.ui.set_tools_hidden(hidden_tools(&ed.settings.borrow()));
        EDITORS.with_borrow_mut(|l| l.push((ed.id, Rc::downgrade(&ed))));
        ed.sync();
        Ok(ed)
    }

    pub fn show(self: &Rc<Self>) -> Result<()> {
        // Big enough for the picture, within the screen it was taken on.
        let (cx, cy) = winutil::cursor_pos();
        let (area, scale) = winutil::work_area(cx, cy);
        let (w, h) = self.st.borrow().media.size();
        let extra = if self.ui.get_is_gif() { 230.0 } else { 150.0 };
        // The screen has the last word, since small screens with large scaling may not even fit the minimum.
        let ww = (w as f32 / scale + 60.0).max(980.0).min(area.w() as f32 / scale * 0.92);
        let wh = (h as f32 / scale + extra).max(600.0).min(area.h() as f32 / scale * 0.9);
        self.ui.window().set_size(slint::LogicalSize::new(ww, wh));
        self.ui.window().set_position(slint::PhysicalPosition::new(
            area.l + ((area.w() - (ww * scale) as i32) / 2).max(0),
            area.t + ((area.h() - (wh * scale) as i32) / 2 - (16.0 * scale) as i32).max(0),
        ));
        self.ui.show()?;
        with_hwnd(&self.ui, |h| {
            winutil::dark_caption(h, CAPTION);
            bring_to_front(h);
        });
        self.ui.invoke_focus_canvas();
        Ok(())
    }

    fn connect(self: &Rc<Self>) {
        let ui = &self.ui;
        macro_rules! on {
            ($set:ident, |$ed:ident $(, $a:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                ui.$set(move |$($a),*| {
                    if let Some($ed) = weak.upgrade() { $body }
                });
            }};
        }
        on!(on_pick_tool, |ed, i| ed.pick_tool(TOOLS[i.clamp(0, 12) as usize]));
        on!(on_pick_color, |ed, i| {
            let c = PALETTE[i.clamp(0, 7) as usize];
            ed.restyle(|d| d.set_style(|st| st.color = c));
        });
        on!(on_size_changed, |ed, v| {
            ed.restyle(|d| {
                d.set_style_live(|st| st.size = v);
                remeasure(d);
            })
        });
        on!(on_size_released, |ed| ed.restyle(|d| d.end_live()));
        on!(on_fill_changed, |ed, v| ed.restyle(|d| d.set_style(|st| st.filled = v)));
        on!(on_outline_changed, |ed, v| {
            ed.restyle(|d| d.set_style(|st| st.outline = v));
            let mut s = ed.settings.borrow_mut();
            s.text_outline = v;
            if let Err(e) = s.save() {
                eprintln!("settings: {e:#}");
            }
        });
        on!(on_undo, |ed| ed.edit(|s| s.doc.undo()));
        on!(on_redo, |ed| ed.edit(|s| s.doc.redo()));
        on!(on_delete, |ed| ed.edit(|s| s.doc.delete_selected()));
        on!(on_duplicate, |ed| ed.edit(|s| s.doc.duplicate_selected()));
        on!(on_reset_crop, |ed| ed.edit(|s| s.doc.change(|c| c.crop = None)));
        on!(on_copy, |ed| ed.finish(After::Copy, None));
        on!(on_save, |ed| ed.finish(After::Save, None));
        on!(on_save_as, |ed| ed.save_as());
        on!(on_pin, |ed| ed.pin());
        on!(on_zoom_by, |ed, f| ed.zoom_center(f));
        on!(on_zoom_fit, |ed| {
            ed.st.borrow_mut().fit = true;
            ed.layout();
        });
        on!(on_zoom_actual, |ed| {
            let z = ed.st.borrow().zoom;
            ed.zoom_center(1.0 / z);
        });
        on!(on_resized, |ed| ed.layout());
        on!(on_mouse, |ed, kind, button, x, y, shift, ctrl| ed.mouse(kind, button, (x, y), shift, ctrl));
        on!(on_wheel, |ed, x, y, dx, dy, ctrl, shift| ed.wheel((x, y), (dx, dy), ctrl, shift));
        on!(on_text_edited, |ed, _t| ed.redraw());
        on!(on_text_done, |ed, _t| ed.commit_text());
        on!(on_toggle_play, |ed| {
            let on = !ed.st.borrow().playing;
            ed.play(on);
        });
        on!(on_seek, |ed, v| {
            ed.play(false);
            ed.seek(v);
        });
        on!(on_trim_edited, |ed| {
            // Show the frame at the handle that moves.
            let total = ed.total() as f32;
            let (a, b) = (ed.ui.get_trim_from(), ed.ui.get_trim_to());
            let old = ed.st.borrow().doc.content.trim.map_or((0.0, 1.0), |t| (t.0 as f32 / total, t.1 as f32 / total));
            ed.pause();
            ed.seek(if (a - old.0).abs() > (b - old.1).abs() { a } else { (b - 0.001).max(0.0) });
        });
        on!(on_trim_released, |ed| {
            let total = ed.total();
            let (a, b) = ((ed.ui.get_trim_from() * total as f32) as u32, (ed.ui.get_trim_to() * total as f32).round() as u32);
            let t = if a == 0 && b >= total { None } else { Some((a, b.max(a + 20).min(total))) };
            ed.edit(|s| s.doc.change(|c| c.trim = t));
        });
        on!(on_speed_picked, |ed, _i| ed.sync());
        on!(on_scale_picked, |ed, _i| ed.sync());
        on!(on_item_timed_changed, |ed, on| {
            let total = ed.total();
            ed.edit(|s| {
                // Start with two seconds from the current position, which is usually what is wanted.
                let a = s.time_ms.min(total.saturating_sub(200));
                s.doc.set_selected_time(on.then_some((a, (a + 2000).min(total))));
            });
        });
        on!(on_item_range_released, |ed| {
            let total = ed.total() as f32;
            let (a, b) = ((ed.ui.get_item_from() * total) as u32, (ed.ui.get_item_to() * total).round() as u32);
            ed.edit(|s| s.doc.set_selected_time(Some((a, b.max(a + 20)))));
        });
        on!(on_cancel_export, |ed| ed.cancel.borrow().store(true, Relaxed));
        let weak = Rc::downgrade(self);
        ui.on_key(move |t, ctrl, shift| {
            let Some(ed) = weak.upgrade() else { return false };
            let used = ed.key(&t, ctrl, shift);
            if used {
                // A command between two clicks separates them. Holding Ctrl or Shift is not a command.
                ed.st.borrow_mut().click = None;
            }
            used
        });
        on!(on_answer, |ed, a| {
            ed.ui.set_question("".into());
            match a {
                1 => ed.close(),
                2 => {
                    ed.close_after.set(true);
                    ed.finish(After::Save, None);
                }
                _ => ed.ui.invoke_focus_canvas(),
            }
        });
        let weak = Rc::downgrade(self);
        ui.window().on_close_requested(move || {
            let Some(ed) = weak.upgrade() else { return slint::CloseRequestResponse::HideWindow };
            ed.commit_text();
            if ed.ui.get_progress() >= 0.0 {
                ed.ask("The GIF is still being created.", "Stop and close", "");
            } else if ed.unsaved() {
                ed.ask("Your changes are not saved or copied yet.", "Discard", "Save");
            } else {
                ed.close();
            }
            slint::CloseRequestResponse::KeepWindowShown
        });
    }

    fn ask(&self, question: &str, no: &str, yes: &str) {
        self.pause();
        self.ui.set_question_no(no.into());
        self.ui.set_question_yes(yes.into());
        self.ui.set_question(question.into());
    }

    fn unsaved(&self) -> bool {
        let s = self.st.borrow();
        s.doc.content != s.done
    }

    /// Whether closing now would lose something.
    pub fn busy(&self) -> bool {
        self.ui.get_progress() >= 0.0 || self.unsaved()
    }

    fn close(&self) {
        self.cancel.borrow().store(true, Relaxed);
        self.play_timer.stop();
        let _ = self.ui.hide();
        if let Some(f) = self.on_close.borrow().as_ref() {
            f();
        }
    }

    fn total(&self) -> u32 {
        match &self.st.borrow().media {
            Media::Gif(f) => f.duration_ms().max(1),
            Media::Image(_) => 1,
        }
    }

    /// Any document change: finishes text input, applies, refreshes.
    fn edit(self: &Rc<Self>, f: impl FnOnce(&mut State)) {
        self.commit_text();
        f(&mut self.st.borrow_mut());
        self.sync();
        self.redraw();
    }

    /// Like `edit`, but text that is being typed stays open.
    fn restyle(self: &Rc<Self>, f: impl FnOnce(&mut Document)) {
        f(&mut self.st.borrow_mut().doc);
        self.style_text_field();
        self.sync();
        self.redraw();
    }

    /// The text field shows the letters exactly where and how they are drawn later.
    fn style_text_field(&self) {
        let s = self.st.borrow();
        let Some(Item { shape: Shape::Text { at, .. }, style, .. }) = s.typing.and_then(|id| s.doc.item(id)) else { return };
        let k = self.ui.window().scale_factor();
        let [r, g, b] = text_ink(style);
        self.ui.set_text_x((at.0 * s.zoom + s.pan.0) / k);
        self.ui.set_text_y((at.1 * s.zoom + s.pan.1) / k);
        self.ui.set_text_size(text_px(style.size) * s.zoom / k);
        self.ui.set_text_color(Color::from_rgb_u8(r, g, b));
    }

    fn pick_tool(self: &Rc<Self>, t: Tool) {
        self.edit(|s| s.doc.set_tool(t));
    }

    /// After tools were switched on or off in the settings.
    pub fn tools_changed(self: &Rc<Self>) {
        let (model, usable) = {
            let s = self.settings.borrow();
            (hidden_tools(&s), s.shows_tool(self.st.borrow().doc.tool))
        };
        self.ui.set_tools_hidden(model);
        if !usable {
            self.pick_tool(Tool::Select);
        }
    }

    // ---- view

    fn canvas_size(&self) -> (f32, f32) {
        let k = self.ui.window().scale_factor();
        ((self.ui.get_area_width() * k).round(), (self.ui.get_area_height() * k).round())
    }

    fn layout(self: &Rc<Self>) {
        self.ui.set_room(self.ui.get_area_width());
        let (cw, ch) = self.canvas_size();
        {
            let mut s = self.st.borrow_mut();
            let (w, h) = (s.doc.w, s.doc.h);
            if s.fit {
                let m = 24.0 * self.ui.window().scale_factor();
                s.zoom = ((cw - 2.0 * m) / w).min((ch - 2.0 * m) / h).clamp(0.02, 1.0);
            }
            s.clamp_pan(cw, ch);
        }
        self.sync();
        self.redraw();
    }

    fn zoom_center(self: &Rc<Self>, f: f32) {
        let (cw, ch) = self.canvas_size();
        self.zoom_at((cw / 2.0, ch / 2.0), f);
    }

    fn zoom_at(self: &Rc<Self>, p: Pt, f: f32) {
        self.commit_text();
        let (cw, ch) = self.canvas_size();
        {
            let mut s = self.st.borrow_mut();
            let mut z = (s.zoom * f).clamp(0.05, 16.0);
            // Snap to 100 % when passing close by, where pixels are exact.
            if (z - 1.0).abs() < 0.04 {
                z = 1.0;
            }
            let img = ((p.0 - s.pan.0) / s.zoom, (p.1 - s.pan.1) / s.zoom);
            s.zoom = z;
            s.pan = (p.0 - img.0 * z, p.1 - img.1 * z);
            s.fit = false;
            s.clamp_pan(cw, ch);
        }
        self.sync();
        self.redraw();
    }

    fn wheel(self: &Rc<Self>, at: Pt, d: Pt, ctrl: bool, shift: bool) {
        let k = self.ui.window().scale_factor();
        if ctrl || !shift && d.0 == 0.0 {
            self.zoom_at((at.0 * k, at.1 * k), 1.0015f32.powf(d.1 * 1.6));
        } else {
            self.commit_text();
            let (cw, ch) = self.canvas_size();
            let mut s = self.st.borrow_mut();
            let (dx, dy) = if shift && d.0 == 0.0 { (d.1, 0.0) } else { d };
            s.pan = (s.pan.0 + dx * k, s.pan.1 + dy * k);
            s.fit = false;
            s.clamp_pan(cw, ch);
            drop(s);
            self.redraw();
        }
    }

    /// Draws at most once per pass of the event loop, however many mouse events arrive.
    fn redraw(self: &Rc<Self>) {
        if !self.redraw_pending.replace(true) {
            let weak = Rc::downgrade(self);
            Timer::single_shot(Duration::ZERO, move || {
                if let Some(ed) = weak.upgrade() {
                    ed.redraw_pending.set(false);
                    ed.draw_now();
                }
            });
        }
    }

    pub fn draw_now(&self) {
        let (cw, ch) = self.canvas_size();
        if cw < 1.0 || ch < 1.0 {
            return;
        }
        let k = self.ui.window().scale_factor();
        let typed = self.ui.get_text_value();
        let mut s = self.st.borrow_mut();
        s.load_frame();
        let s = &*s;
        let view = View { w: cw as u32, h: ch as u32, zoom: s.zoom, origin: (0.0, 0.0), offset: s.pan };
        let ex = Extras {
            ui_scale: k,
            selected: s.doc.selected,
            cropping: s.doc.tool == Tool::Crop,
            typing: s.typing.map(|id| (id, typed.as_str())),
        };
        let (base, id) = s.base();
        match with_renderer(|r| r.draw(base, id, &s.doc.content, s.time_ms, &view, &ex)) {
            Ok(img) => self.ui.set_canvas(to_slint(&img)),
            Err(e) => eprintln!("draw: {e:#}"),
        }
    }

    /// Copies the document state into the interface.
    fn sync(&self) {
        let ui = &self.ui;
        let s = self.st.borrow();
        let d = &s.doc;
        ui.set_tool(TOOLS.iter().position(|t| *t == d.tool).unwrap_or(0) as i32);
        ui.set_can_undo(d.can_undo());
        ui.set_can_redo(d.can_redo());
        ui.set_has_selection(d.selected_item().is_some());
        ui.set_has_crop(d.content.crop.is_some());
        ui.set_filled(d.style.filled);
        ui.set_outlined(d.style.outline);
        // A filled background makes an outline pointless.
        let is_text = d.selected_item().map_or(d.tool == Tool::Text, |i| matches!(i.shape, Shape::Text { .. }));
        ui.set_can_outline(is_text && !d.style.filled);
        ui.set_size(d.style.size);
        ui.set_color_index(PALETTE.iter().position(|c| *c == d.style.color).map_or(-1, |i| i as i32));
        let fillable = |i: &Item| matches!(i.shape, Shape::Box(_) | Shape::Ellipse(_) | Shape::Text { .. });
        ui.set_can_fill(d.selected_item().map_or(matches!(d.tool, Tool::Box | Tool::Ellipse | Tool::Text), fillable));
        ui.set_zoom_text(format!("{}%", (s.zoom * 100.0).round()).into());
        let o = d.output_rect();
        let scale = if s.media.is_gif() { SCALES[ui.get_scale_index().clamp(0, 2) as usize] } else { 1.0 };
        ui.set_info(format!("{} × {}", (o.w * scale).round(), (o.h * scale).round()).into());
        if let Media::Gif(f) = &s.media {
            let total = f.duration_ms().max(1) as f32;
            let (a, b) = d.content.trim.map_or((0.0, total), |t| (t.0 as f32, t.1 as f32));
            // A handle that is being dragged is ahead of the document.
            if !ui.get_trim_held() {
                ui.set_trim_from(a / total);
                ui.set_trim_to(b / total);
            }
            ui.set_playhead(s.time_ms as f32 / total);
            let speed = SPEEDS[ui.get_speed_index().clamp(0, 3) as usize] as f32;
            ui.set_time_text(format!("{:.1} s of {:.1} s", ((s.time_ms as f32 - a).max(0.0)) / 1000.0 / speed, (b - a) / 1000.0 / speed).into());
            let time = d.selected_item().and_then(|i| i.time);
            ui.set_item_timed(time.is_some());
            let (ia, ib) = time.map_or((0.0, total), |t| (t.0 as f32, t.1 as f32));
            if !ui.get_item_held() {
                ui.set_item_from(ia / total);
                ui.set_item_to((ib / total).min(1.0));
            }
            ui.set_item_text(if time.is_some() { format!("{:.1} - {:.1} s", ia / 1000.0, ib / 1000.0) } else { "always".into() }.into());
        }
    }

    pub fn toast(self: &Rc<Self>, t: impl Into<SharedString>) {
        self.ui.set_toast(t.into());
        let weak = self.ui.as_weak();
        self.toast_timer.start(TimerMode::SingleShot, Duration::from_millis(2600), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast("".into());
            }
        });
    }

    // ---- input

    fn mouse(self: &Rc<Self>, kind: i32, button: i32, at: Pt, shift: bool, ctrl: bool) {
        let k = self.ui.window().scale_factor();
        let c = (at.0 * k, at.1 * k);
        let typing = kind == 0 && self.st.borrow().typing.is_some();
        if typing {
            self.commit_text();
        }
        let (cw, ch) = self.canvas_size();
        let mut s = self.st.borrow_mut();
        // Moving away ends a possible double click, so quick strokes from the same spot stay strokes.
        let last = s.click.filter(|l| (l.at.0 - c.0).abs().max((l.at.1 - c.1).abs()) <= 4.0 * k);
        s.click = last;
        if kind == 0 {
            let last = last.filter(|l| !l.second && l.when.elapsed() <= winutil::double_click_time());
            let rev = last.map_or(s.doc.revision_of_content(), |l| l.rev);
            s.click = (button == 0).then_some(Press { at: c, when: Instant::now(), rev, second: last.is_some() });
        }
        if typing && !ctrl {
            // This click only ends text input.
            s.swallow = true;
            return;
        }
        if s.swallow {
            s.swallow = kind != 2;
            return;
        }
        let p = ((c.0 - s.pan.0) / s.zoom, (c.1 - s.pan.1) / s.zoom);
        match (kind, button) {
            (0, 0) => {
                let slack = 6.0 * k / s.zoom;
                let ms = s.time_ms;
                let click = if ctrl {
                    s.doc.grab(p, slack, ms);
                    Click::Nothing
                } else {
                    s.doc.press(p, slack, ms)
                };
                match click {
                    Click::EditText(id) => {
                        s.click = None;
                        drop(s);
                        self.start_typing(id);
                        return;
                    }
                    Click::Nothing => {}
                }
            }
            (0, _) => s.panning = Some(c),
            (1, _) => {
                if let Some(from) = s.panning {
                    s.pan = (s.pan.0 + c.0 - from.0, s.pan.1 + c.1 - from.1);
                    s.panning = Some(c);
                    s.fit = false;
                    s.clamp_pan(cw, ch);
                } else if s.doc.is_dragging() {
                    s.doc.drag_to(p, shift);
                } else {
                    return;
                }
            }
            (_, 0) => {
                if let Some(l) = s.click.filter(|l| l.second) {
                    s.click = None;
                    let (slack, ms) = (6.0 * k / s.zoom, s.time_ms);
                    if let Some(id) = s.doc.double_click(p, slack, ms, l.rev) {
                        drop(s);
                        self.start_typing(id);
                        return;
                    }
                }
                s.doc.release();
            }
            _ => s.panning = None,
        }
        drop(s);
        if kind != 1 {
            self.sync();
        }
        self.redraw();
    }

    fn start_typing(self: &Rc<Self>, id: u64) {
        {
            let mut s = self.st.borrow_mut();
            let Some(Item { shape: Shape::Text { text, .. }, .. }) = s.doc.item(id) else { return };
            self.ui.set_text_value(text.as_str().into());
            s.typing = Some(id);
        }
        self.style_text_field();
        self.ui.set_typing(true);
        self.sync();
        self.redraw();
        // The field becomes focusable only after the property change went through.
        let weak = self.ui.as_weak();
        Timer::single_shot(Duration::ZERO, move || {
            if let Some(ui) = weak.upgrade() {
                ui.invoke_focus_text();
            }
        });
    }

    fn commit_text(self: &Rc<Self>) {
        let Some(id) = self.st.borrow_mut().typing.take() else { return };
        let text = self.ui.get_text_value().to_string();
        self.ui.set_typing(false);
        {
            let mut s = self.st.borrow_mut();
            let size = s.doc.item(id).map_or(4.0, |i| i.style.size);
            let m = with_renderer(|r| Ok(r.measure(&text, size))).unwrap_or_default();
            s.doc.set_text(id, &text, m);
            if s.doc.item(id).is_some() {
                if s.doc.tool == Tool::Text {
                    // Lets the user move the new text right away.
                    s.doc.set_tool(Tool::Select);
                }
                s.doc.select(Some(id));
            }
        }
        self.ui.invoke_focus_canvas();
        self.sync();
        self.redraw();
    }

    fn key(self: &Rc<Self>, t: &str, ctrl: bool, shift: bool) -> bool {
        use slint::platform::Key;
        let is = |k: Key| t == SharedString::from(k).as_str();
        let step = if shift { 10.0 } else { 1.0 };
        let low = t.to_lowercase();
        if ctrl {
            match low.as_str() {
                "z" if shift => self.edit(|s| s.doc.redo()),
                "z" => self.edit(|s| s.doc.undo()),
                "y" => self.edit(|s| s.doc.redo()),
                "d" => self.edit(|s| s.doc.duplicate_selected()),
                "c" => self.finish(After::Copy, None),
                "s" if shift => self.save_as(),
                "s" => self.finish(After::Save, None),
                "0" => {
                    self.st.borrow_mut().fit = true;
                    self.layout();
                }
                "1" => {
                    let z = self.st.borrow().zoom;
                    self.zoom_center(1.0 / z);
                }
                "+" | "=" => self.zoom_center(1.25),
                "-" => self.zoom_center(0.8),
                _ => return false,
            }
            return true;
        }
        if is(Key::Delete) || is(Key::Backspace) {
            self.edit(|s| s.doc.delete_selected());
        } else if is(Key::Escape) {
            self.edit(|s| {
                s.doc.cancel_drag();
                s.doc.select(None);
            });
        } else if is(Key::LeftArrow) {
            self.edit(|s| s.doc.nudge(-step, 0.0));
        } else if is(Key::RightArrow) {
            self.edit(|s| s.doc.nudge(step, 0.0));
        } else if is(Key::UpArrow) {
            self.edit(|s| s.doc.nudge(0.0, -step));
        } else if is(Key::DownArrow) {
            self.edit(|s| s.doc.nudge(0.0, step));
        } else if t == " " && self.ui.get_is_gif() {
            let on = !self.st.borrow().playing;
            self.play(on);
        } else if let Some(i) = (low.len() == 1).then(|| TOOL_KEYS.find(&low)).flatten().filter(|i| self.settings.borrow().shows_tool(TOOLS[*i])) {
            self.pick_tool(TOOLS[i]);
        } else {
            return false;
        }
        true
    }

    // ---- playback

    fn seek(self: &Rc<Self>, v: f32) {
        let total = self.total();
        self.st.borrow_mut().time_ms = ((v * total as f32) as u32).min(total - 1);
        let s = self.st.borrow();
        self.ui.set_playhead(s.time_ms as f32 / total as f32);
        drop(s);
        self.redraw();
    }

    fn play(self: &Rc<Self>, on: bool) {
        if on {
            self.commit_text();
        }
        {
            let mut s = self.st.borrow_mut();
            s.playing = on;
            s.last_tick = Instant::now();
        }
        self.ui.set_playing(on);
        if !on {
            self.pause();
            self.sync();
            return;
        }
        let weak = Rc::downgrade(self);
        self.play_timer.start(TimerMode::Repeated, Duration::from_millis(15), move || {
            if let Some(ed) = weak.upgrade() {
                ed.tick();
            }
        });
    }

    /// Stops playback and touches nothing else.
    fn pause(&self) {
        self.st.borrow_mut().playing = false;
        self.ui.set_playing(false);
        self.play_timer.stop();
    }

    fn tick(self: &Rc<Self>) {
        let speed = SPEEDS[self.ui.get_speed_index().clamp(0, 3) as usize];
        let total = self.total();
        {
            let mut s = self.st.borrow_mut();
            let dt = (s.last_tick.elapsed().as_secs_f64() * 1000.0 * speed) as u32;
            if dt == 0 {
                return;
            }
            s.last_tick = Instant::now();
            let (a, b) = s.doc.content.trim.unwrap_or((0, total));
            let t = s.time_ms + dt;
            s.time_ms = if t >= b || t < a { a } else { t };
        }
        self.sync();
        self.redraw();
    }

    // ---- output

    fn stem(&self) -> String {
        let s = self.st.borrow();
        s.original.as_ref().and_then(|p| p.file_stem()).map_or_else(
            || format!("HDRSnap_{}", winutil::timestamp()),
            |n| format!("{}_edited", n.to_string_lossy().trim_end_matches("_edited")),
        )
    }

    /// Edits never overwrite the original. The first save picks a new name, later saves update that file.
    fn output_path(&self, ext: &str) -> Result<PathBuf> {
        if let Some(p) = self.st.borrow().output.clone() {
            return Ok(p);
        }
        let folder = self.settings.borrow().folder.clone();
        std::fs::create_dir_all(&folder)?;
        Ok(free_name(&folder, &self.stem(), ext))
    }

    fn save_as(self: &Rc<Self>) {
        self.commit_text();
        let ext = if self.ui.get_is_gif() { "gif" } else { "png" };
        let name = format!("{}.{ext}", self.stem());
        let id = self.id;
        winutil::dialog(
            hwnd(self.ui.window()),
            move |owner| winutil::save_dialog(owner, &name, ext),
            move |p| {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ed) = find(id) {
                        ed.finish(After::Save, Some(p));
                    }
                });
            },
        );
    }

    fn pin(self: &Rc<Self>) {
        self.commit_text();
        let media = {
            let s = self.st.borrow();
            match &s.media {
                Media::Image(_) => Some(s.render_image().map(|i| Media::Image(Arc::new(i)))),
                Media::Gif(f) => (s.doc.content == Content::default()).then(|| Ok(Media::Gif(f.clone()))),
            }
        };
        match media {
            Some(Ok(m)) => self.hand_to_pin(m),
            Some(Err(e)) => self.toast(format!("Could not pin: {e:#}")),
            // An edited recording has to be created first. Showing the original could reveal hidden areas.
            None => self.finish(After::Pin, None),
        }
    }

    fn hand_to_pin(&self, m: Media) {
        if let Some(f) = self.on_pin.borrow().as_ref() {
            f(m)
        }
    }

    fn finish(self: &Rc<Self>, what: After, path: Option<PathBuf>) {
        self.commit_text();
        if self.ui.get_progress() >= 0.0 {
            return;
        }
        if self.ui.get_is_gif() {
            self.finish_gif(what, path);
            return;
        }
        let path = match (what, path) {
            (After::Copy | After::Pin, _) => None,
            (After::Save, Some(p)) => Some(p),
            (After::Save, None) => match self.output_path("png") {
                Ok(p) => Some(p),
                Err(e) => return self.finished(what, None, Content::default(), Err(e)),
            },
        };
        let img = match self.st.borrow().render_image() {
            Ok(i) => i,
            Err(e) => return self.finished(what, None, Content::default(), Err(e)),
        };
        if let Some(p) = &path {
            self.st.borrow_mut().output = Some(p.clone());
        }
        let content = self.st.borrow().doc.content.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Result<()>>();
        let target = path.clone();
        std::thread::spawn(move || {
            let r = img.encode_png().and_then(|png| match &target {
                Some(p) => write_file(p, &png),
                None => clipboard::copy_image(&img, &png),
            });
            let _ = tx.send(r);
        });
        // Strong on purpose: the editor stays until the result is known, so an error can always be shown.
        let ed = self.clone();
        poll(rx, move |r| ed.finished(what, path, content, r));
    }

    /// The end of every save, copy and pin.
    fn finished(self: &Rc<Self>, what: After, path: Option<PathBuf>, content: Content, r: Result<()>) {
        let ok = r.is_ok();
        let msg = done_message(what, path.as_deref(), &r);
        if ok && what != After::Pin {
            self.st.borrow_mut().done = content;
        }
        let close = self.close_after.take();
        if !self.ui.window().is_visible() {
            if !ok {
                std::thread::spawn(move || winutil::message_box("HDRSnap", &msg));
            }
        } else if ok && close {
            self.close();
        } else {
            self.toast(msg);
        }
    }

    fn finish_gif(self: &Rc<Self>, what: After, path: Option<PathBuf>) {
        let (speed, scale) = (self.ui.get_speed_index().clamp(0, 3) as usize, self.ui.get_scale_index().clamp(0, 2) as usize);
        // Only saving writes to the user's file. Copies and pins get their own, or they would replace a saved
        // version that has another size or speed.
        let path = match (what, path) {
            (After::Save, Some(p)) => Ok(p),
            (After::Save, None) => self.output_path("gif"),
            _ => Ok(temp_file("gif")),
        };
        let path = match path {
            Ok(p) => p,
            Err(e) => return self.finished(what, None, Content::default(), Err(e)),
        };
        let (frames, id, content, rev, ready) = {
            let s = self.st.borrow();
            let Media::Gif(f) = &s.media else { return };
            let rev = s.doc.revision_of_content();
            // Nothing changed since the last export: that file can be used again.
            let ready = s.exported.as_ref().filter(|e| (e.0, e.1, e.2) == (rev, speed, scale) && e.3.exists()).map(|e| e.3.clone());
            (f.clone(), s.media_id, s.doc.content.clone(), rev, ready)
        };
        self.pause();
        let cancel = Arc::new(AtomicBool::new(false));
        *self.cancel.borrow_mut() = cancel.clone();
        self.ui.set_progress(0.0);
        if what == After::Save {
            self.st.borrow_mut().output = Some(path.clone());
        }
        let ui = self.ui.as_weak();
        // The result comes back through a channel because the editor itself must stay on this thread.
        let (tx, rx) = std::sync::mpsc::channel::<Result<(PathBuf, Option<Media>)>>();
        {
            let (path, cancel) = (path.clone(), cancel.clone());
            std::thread::spawn(move || {
                let mut last = Instant::now();
                let file = match ready {
                    Some(r) if what != After::Save || r == path => Ok(r),
                    Some(r) => std::fs::copy(&r, &path).map(|_| path).map_err(Into::into),
                    None => export::gif(&frames, id, &content, SPEEDS[speed], SCALES[scale], &path, |p| {
                        if last.elapsed() > Duration::from_millis(40) {
                            last = Instant::now();
                            let _ = ui.upgrade_in_event_loop(move |ui| {
                                if ui.get_progress() >= 0.0 {
                                    ui.set_progress(p)
                                }
                            });
                        }
                        !cancel.load(Relaxed)
                    })
                    .map(|_| path),
                };
                let _ = tx.send(file.and_then(|p| {
                    let pin = match what {
                        After::Copy => clipboard::copy_file(&p).map(|_| None)?,
                        After::Pin => Some(Media::load(&p)?),
                        After::Save => None,
                    };
                    Ok((p, pin))
                }));
            });
        }
        let content = self.st.borrow().doc.content.clone();
        let ed = self.clone();
        poll(rx, move |r| {
            ed.ui.set_progress(-1.0);
            if cancel.load(Relaxed) {
                ed.close_after.set(false);
                return; // The user stopped it.
            }
            let r = r.map(|(file, pin)| {
                ed.st.borrow_mut().exported = Some((rev, speed, scale, file));
                if let Some(m) = pin {
                    ed.hand_to_pin(m);
                }
            });
            ed.finished(what, Some(path), content, r);
        });
    }
}

/// Which of `TOOLS` are switched off, for the interface.
pub fn hidden_tools(s: &Settings) -> ModelRc<bool> {
    ModelRc::new(VecModel::from_iter(TOOLS.map(|t| !s.shows_tool(t))))
}

/// Checks a channel from the event loop until the result arrives.
fn poll<T: 'static>(rx: std::sync::mpsc::Receiver<Result<T>>, f: impl FnOnce(Result<T>) + 'static) {
    use std::sync::mpsc::TryRecvError::*;
    Timer::single_shot(Duration::from_millis(20), move || match rx.try_recv() {
        Ok(v) => f(v),
        Err(Empty) => poll(rx, f),
        Err(Disconnected) => f(Err(anyhow::anyhow!("something went wrong inside HDRSnap"))),
    });
}

fn done_message(what: After, path: Option<&Path>, r: &Result<()>) -> String {
    let name = path.and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    match (r, what) {
        (Ok(()), After::Copy) => "Copied to the clipboard".into(),
        (Ok(()), After::Save) => format!("Saved as {name}"),
        (Ok(()), After::Pin) => "Pinned".into(),
        (Err(e), After::Copy) => format!("Could not copy: {e:#}"),
        (Err(e), After::Save) => format!("Could not save: {e:#}"),
        (Err(e), After::Pin) => format!("Could not pin: {e:#}"),
    }
}

thread_local! {
    /// Lets results from other threads find their editor, if it is still there.
    static EDITORS: RefCell<Vec<(u64, std::rc::Weak<Editor>)>> = const { RefCell::new(Vec::new()) };
}

fn find(id: u64) -> Option<Rc<Editor>> {
    EDITORS.with_borrow_mut(|l| {
        l.retain(|e| e.1.strong_count() > 0);
        l.iter().find(|e| e.0 == id).and_then(|e| e.1.upgrade())
    })
}

fn remeasure(d: &mut Document) {
    let _ = with_renderer(|r| {
        d.remeasure(|t, s| r.measure(t, s));
        Ok(())
    });
}

impl State {
    fn load_frame(&mut self) {
        if let Media::Gif(f) = &self.media {
            let i = f.at(self.time_ms);
            if self.frame.as_ref().is_none_or(|x| x.0 != i) {
                self.frame = Some((i, f.get(i)));
            }
        }
    }

    fn base(&self) -> (&Image8, u64) {
        match (&self.media, &self.frame) {
            (Media::Image(i), _) => (i, self.media_id),
            (Media::Gif(_), Some((n, f))) => (f, self.media_id + *n as u64),
            _ => unreachable!("load_frame runs first"),
        }
    }

    fn render_image(&self) -> Result<Image8> {
        let Media::Image(i) = &self.media else { anyhow::bail!("not a still picture") };
        with_renderer(|r| r.export(i, self.media_id, &self.doc.content, (self.doc.w, self.doc.h), 0))
    }

    /// Centres small pictures and keeps large ones from being pushed out of sight.
    fn clamp_pan(&mut self, cw: f32, ch: f32) {
        let axis = |pan: f32, size: f32, view: f32| {
            if size <= view { ((view - size) / 2.0).round() } else { pan.clamp(view - size - view * 0.25, view * 0.25).round() }
        };
        self.pan = (axis(self.pan.0, self.doc.w * self.zoom, cw), axis(self.pan.1, self.doc.h * self.zoom, ch));
    }
}

