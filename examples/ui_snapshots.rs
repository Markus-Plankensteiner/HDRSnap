//! Opens every window far off screen without taking focus, drives the editor with simulated mouse and
//! keyboard input, saves pictures of all of it, and checks the files the editor writes.
//! Usage: ui_snapshots <picture.png> <output folder>

use hdrsnap::editor::{Editor, Media};
use hdrsnap::frames::Frames;
use hdrsnap::image8::Image8;
use hdrsnap::annotate::Tool;
use hdrsnap::settings::Settings;
use hdrsnap::ui::*;
use slint::platform::{PointerEventButton as B, WindowEvent as E};
use slint::{ComponentHandle, LogicalPosition as P, LogicalSize, ModelRc, PhysicalPosition, Timer, VecModel};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

type Step = Box<dyn FnOnce()>;

fn run(mut steps: std::collections::VecDeque<(u64, Step)>) {
    match steps.pop_front() {
        Some((wait, f)) => Timer::single_shot(Duration::from_millis(wait), move || {
            f();
            run(steps)
        }),
        None => {
            let _ = slint::quit_event_loop();
        }
    }
}

fn drag(w: &slint::Window, a: (f32, f32), b: (f32, f32)) {
    let p = |x: (f32, f32)| P::new(x.0, x.1);
    w.dispatch_event(E::PointerMoved { position: p(a) });
    w.dispatch_event(E::PointerPressed { position: p(a), button: B::Left });
    for i in 1..=12 {
        let t = i as f32 / 12.0;
        w.dispatch_event(E::PointerMoved { position: P::new(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t + (t * 6.28).sin() * 10.0 * (1.0 - t)) });
    }
    w.dispatch_event(E::PointerReleased { position: p(b), button: B::Left });
}

/// A click without any movement.
fn click(w: &slint::Window, at: (f32, f32)) {
    let position = P::new(at.0, at.1);
    w.dispatch_event(E::PointerMoved { position });
    w.dispatch_event(E::PointerPressed { position, button: B::Left });
    w.dispatch_event(E::PointerReleased { position, button: B::Left });
}

fn key(w: &slint::Window, t: &str) {
    w.dispatch_event(E::KeyPressed { text: t.into() });
    w.dispatch_event(E::KeyReleased { text: t.into() });
}

fn off(w: &slint::Window, size: Option<(f32, f32)>) {
    if let Some(s) = size {
        w.set_size(LogicalSize::new(s.0, s.1));
    }
    w.set_position(PhysicalPosition::new(-30000, -30000));
}

fn main() -> anyhow::Result<()> {
    hdrsnap::capture::init_process();
    let mut args = std::env::args().skip(1);
    let picture = Image8::load_png(&PathBuf::from(args.next().unwrap()))?;
    let out = PathBuf::from(args.next().unwrap());
    let saved = out.join("saved");
    std::fs::create_dir_all(&saved)?;
    for f in std::fs::read_dir(&saved)?.flatten() {
        std::fs::remove_file(f.path())?;
    }
    // The editor remembers some choices. They must not end up in the user's settings.
    unsafe { std::env::set_var("HDRSNAP_DATA", out.join("data")) };
    init_backend()?;
    let settings = Rc::new(RefCell::new(Settings { folder: saved.clone(), ..Default::default() }));
    let mut steps: std::collections::VecDeque<(u64, Step)> = Default::default();
    let snap = {
        let out = out.clone();
        move |w: &slint::Window, name: &str| match snapshot(w).and_then(|i| i.save_png(&out.join(name))) {
            Ok(()) => println!("ok    {name}"),
            Err(e) => println!("FAIL  {name}: {e:#}"),
        }
    };
    macro_rules! step {
        ($wait:expr, [$($c:ident),*], $b:block) => {{ $(let $c = $c.clone();)* steps.push_back(($wait, Box::new(move || $b))); }};
    }

    // ---- still picture
    let ed = quietly(|| Editor::new(Media::Image(Arc::new(picture.clone())), None, settings.clone()))?;
    off(ed.ui.window(), Some((1240.0, 780.0)));
    ed.ui.show()?;
    step!(400, [ed], {
        let w = ed.ui.window();
        for (tool, a, b) in [
            ("a", (420.0, 420.0), (300.0, 300.0)),
            ("b", (640.0, 200.0), (900.0, 330.0)),
            ("e", (620.0, 400.0), (780.0, 480.0)),
            ("h", (330.0, 560.0), (560.0, 560.0)),
            ("p", (820.0, 420.0), (1000.0, 520.0)),
            ("u", (300.0, 640.0), (480.0, 700.0)),
            ("x", (520.0, 640.0), (700.0, 700.0)),
            ("r", (740.0, 640.0), (900.0, 700.0)),
            ("l", (940.0, 640.0), (1050.0, 700.0)),
        ] {
            key(w, tool);
            drag(w, a, b);
        }
        key(w, "n");
        drag(w, (560.0, 180.0), (560.0, 180.0));
        drag(w, (560.0, 240.0), (560.0, 240.0));
        key(w, "t");
        drag(w, (700.0, 540.0), (700.0, 540.0));
    });
    step!(200, [ed], {
        for c in "Look here!".chars() {
            key(ed.ui.window(), &c.to_string());
        }
    });
    step!(200, [ed, snap], { snap(ed.ui.window(), "editor_typing.png") });
    step!(50, [ed], { drag(ed.ui.window(), (200.0, 750.0), (200.0, 750.0)) });
    step!(200, [ed, snap], { snap(ed.ui.window(), "editor.png") });
    step!(50, [ed], { ed.ui.invoke_save() });
    let first = saved.clone();
    step!(700, [ed, first], {
        let n = std::fs::read_dir(&first).unwrap().flatten().count();
        println!("{}  editor saved {n} file, message: {}", if n == 1 { "ok   " } else { "FAIL " }, ed.ui.get_toast());
        key(ed.ui.window(), "c");
        drag(ed.ui.window(), (300.0, 190.0), (960.0, 600.0));
    });
    step!(200, [ed, snap], { snap(ed.ui.window(), "editor_crop.png") });
    step!(50, [ed], {
        for _ in 0..40 {
            ed.ui.invoke_undo();
        }
        println!("{}  everything can be undone", if !ed.ui.get_can_undo() && ed.ui.get_can_redo() { "ok   " } else { "FAIL " });
        ed.ui.invoke_pick_tool(0);
        ed.ui.invoke_zoom_actual();
    });
    step!(200, [ed, snap], {
        snap(ed.ui.window(), "editor_100.png");
        let _ = ed.ui.hide();
    });

    // ---- recording
    let mut f = Frames::new(640, 360);
    for i in 0..60u32 {
        let mut img = picture.crop(100, 100, 640, 360);
        img.blit(&Image8::from_px(50, 50, [255, 120, 0, 255].repeat(2500)), 20 + i as i32 * 9, 150);
        f.push(&img, 50);
    }
    let f = Arc::new(f);
    let g = quietly(|| Editor::new(Media::Gif(f.clone()), None, settings.clone()))?;
    off(g.ui.window(), Some((1100.0, 720.0)));
    g.ui.show()?;
    step!(200, [g], {
        let w = g.ui.window();
        key(w, "b");
        drag(w, (400.0, 250.0), (560.0, 350.0));
        g.ui.invoke_seek(0.4);
        g.ui.invoke_item_timed_changed(true);
    });
    step!(200, [g, snap], { snap(g.ui.window(), "editor_gif.png") });
    // The box that was just drawn has to be in the pinned version.
    let pinned: Rc<RefCell<Option<Media>>> = Default::default();
    let p2 = pinned.clone();
    let since = Rc::new(std::cell::Cell::new(std::time::Instant::now()));
    let started = since.clone();
    *g.on_pin.borrow_mut() = Some(Box::new(move |m| {
        println!("info   pinning took {} ms", since.get().elapsed().as_millis());
        *p2.borrow_mut() = Some(m);
    }));
    step!(50, [g, started], {
        started.set(std::time::Instant::now());
        g.ui.invoke_pin();
    });
    step!(1500, [pinned], {
        let red = |f: &Frames, ms: u32| {
            let i = f.get(f.at(ms));
            i.px.chunks(4).filter(|p| p[0] > 230 && p[1] < 90 && p[2] < 100).count()
        };
        match pinned.borrow().as_ref() {
            Some(Media::Gif(f)) => println!("{}  pinned GIF has the edit, only while it is meant to show ({} / {} red pixels)", if red(f, 200) < 50 && red(f, 2000) > 500 { "ok   " } else { "FAIL " }, red(f, 200), red(f, 2000)),
            _ => println!("FAIL  edited GIF was not pinned"),
        }
    });
    step!(20, [g], { drag(g.ui.window(), (65.0, 646.0), (161.0, 646.0)) });
    step!(50, [g], {
        let t = g.ui.get_trim_from();
        println!("{}  trimming with the mouse: starts at {:.0} %", if (t - 0.2).abs() < 0.02 { "ok   " } else { "FAIL " }, t * 100.0);
        drag(g.ui.window(), (31.0, 646.0), (31.0, 646.0));
    });
    step!(400, [g], {
        let on = g.ui.get_playing() && g.ui.get_playhead() > 0.2;
        drag(g.ui.window(), (31.0, 646.0), (31.0, 646.0));
        println!("{}  play and pause with the mouse", if on && !g.ui.get_playing() { "ok   " } else { "FAIL " });
    });
    step!(50, [g], {
        g.ui.set_trim_from(0.1);
        g.ui.set_trim_to(0.8);
        g.ui.invoke_trim_released();
        g.ui.set_speed_index(3);
        g.ui.invoke_speed_picked(3);
        g.ui.set_scale_index(2);
        g.ui.invoke_scale_picked(2);
        g.ui.invoke_save();
    });
    step!(30, [g, snap], { snap(g.ui.window(), "editor_export.png") });
    step!(2500, [g, saved], {
        let p = std::fs::read_dir(&saved).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|e| e == "gif"));
        match p.map(|p| hdrsnap::gifio::load(&p)) {
            Some(Ok(r)) => println!("{}  GIF is {}x{}, {} ms (expected 320x180, about 1050)", if (r.w, r.h) == (320, 180) && r.duration_ms().abs_diff(1050) <= 10 { "ok   " } else { "FAIL " }, r.w, r.h, r.duration_ms()),
            Some(Err(e)) => println!("FAIL  GIF unreadable: {e:#}"),
            None => println!("FAIL  no GIF saved, message: {}", g.ui.get_toast()),
        }
        let _ = g.ui.hide();
    });

    // ---- Ctrl moves with every tool, a double click edits text with every tool
    let m = quietly(|| Editor::new(Media::Image(Arc::new(picture.clone())), None, settings.clone()))?;
    off(m.ui.window(), Some((1240.0, 780.0)));
    m.ui.show()?;
    let check = |ok: bool, what: String| println!("{}  {what}", if ok { "ok   " } else { "FAIL " });
    const EMPTY: (f32, f32) = (200.0, 740.0);
    // Where the text is on the canvas, seen from the text field that opens on it.
    let place = Rc::new(std::cell::Cell::new((0.0f32, 0.0f32)));
    let ctrl = |w: &slint::Window, down: bool| {
        let text: slint::SharedString = slint::platform::Key::Control.into();
        w.dispatch_event(if down { E::KeyPressed { text } } else { E::KeyReleased { text } });
    };
    step!(200, [m], {
        key(m.ui.window(), "t");
        click(m.ui.window(), (500.0, 300.0));
    });
    step!(150, [m, place], {
        for c in "Hello".chars() {
            key(m.ui.window(), &c.to_string());
        }
        place.set((m.ui.get_text_x(), m.ui.get_text_y()));
        click(m.ui.window(), EMPTY);
    });
    step!(150, [m], {
        let w = m.ui.window();
        key(w, "b");
        ctrl(w, true);
        // Windows repeats a key that is held down.
        ctrl(w, true);
        drag(w, (520.0, 300.0), (720.0, 420.0));
        check(m.ui.get_tool() == 3 && m.ui.get_has_selection() && !m.ui.get_typing(), format!("Ctrl moves a text, the box tool stays (tool {})", m.ui.get_tool()));
        drag(w, (300.0, 200.0), (400.0, 260.0));
        check(!m.ui.get_has_selection(), "Ctrl on an empty spot draws nothing".into());
        ctrl(w, false);
        click(w, (720.0, 420.0));
        click(w, (720.0, 420.0));
    });
    step!(150, [m, place, snap], {
        let (a, b) = (place.get(), (m.ui.get_text_x(), m.ui.get_text_y()));
        let moved = (b.0 - a.0, b.1 - a.1);
        check(m.ui.get_typing() && m.ui.get_text_value() == "Hello", format!("double click opens the text: \"{}\"", m.ui.get_text_value()));
        check((moved.0 - 200.0).abs() < 1.5 && (moved.1 - 120.0).abs() < 1.5, format!("it was moved by {:.0}, {:.0} (expected 200, 120)", moved.0, moved.1));
        snap(m.ui.window(), "editor_double_click.png");
        for c in "Bye".chars() {
            key(m.ui.window(), &c.to_string());
        }
        click(m.ui.window(), EMPTY);
    });
    step!(150, [m], {
        check(!m.ui.get_typing() && m.ui.get_tool() == 3, "the box tool stays after editing".into());
        // Quick strokes from the same spot are strokes.
        let w = m.ui.window();
        key(w, "p");
        drag(w, (720.0, 420.0), (760.0, 460.0));
        drag(w, (720.0, 420.0), (760.0, 380.0));
        check(!m.ui.get_typing(), "quick pen strokes on a text do not open it".into());
        m.ui.invoke_undo();
        m.ui.invoke_undo();
        // Numbers are placed with a single click, so a double click has to take that one back.
        key(w, "n");
        click(w, (720.0, 420.0));
        click(w, (720.0, 420.0));
    });
    step!(150, [m], {
        check(m.ui.get_typing() && m.ui.get_text_value() == "Bye", format!("double click with the number tool opens \"{}\"", m.ui.get_text_value()));
        click(m.ui.window(), EMPTY);
    });
    step!(150, [m, snap], {
        snap(m.ui.window(), "editor_ctrl.png");
        // Placed, moved, retyped: nothing else may be left to undo.
        let mut n = 0;
        while m.ui.get_can_undo() && n < 50 {
            m.ui.invoke_undo();
            n += 1;
        }
        check(n == 3, format!("{n} undo steps (expected 3)"));
        let _ = m.ui.hide();
    });

    // ---- typing looks like the finished text
    let dark = Image8::from_px(1100, 620, [28u8, 28, 28, 255].repeat(1100 * 620));
    let o = quietly(|| Editor::new(Media::Image(Arc::new(dark)), None, settings.clone()))?;
    off(o.ui.window(), Some((1240.0, 780.0)));
    o.ui.show()?;
    let before: Rc<RefCell<Option<Image8>>> = Default::default();
    // Number of pixels around the letters that clearly changed since the last picture. Leaves out the frame.
    let changed = |o: &Editor, before: &RefCell<Option<Image8>>, keep: bool| {
        let k = o.ui.window().scale_factor();
        let at = |v: f32| (v * k) as i32;
        let now = snapshot(o.ui.window()).unwrap().crop(at(298.0), at(342.0), at(480.0) as u32, at(114.0) as u32);
        let n = before.borrow().as_ref().map_or(0, |b| b.px.chunks_exact(4).zip(now.px.chunks_exact(4)).filter(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) > 60)).count());
        if keep {
            *before.borrow_mut() = Some(now);
        }
        n
    };
    const TEXT: &str = "Test agj 85%";
    for (name, outline, filled, color) in [("outline", true, false, 0), ("plain", false, false, 0), ("filled", false, true, 1)] {
        step!(100, [o], {
            o.ui.invoke_pick_tool(7);
            o.ui.invoke_pick_color(color);
            o.ui.invoke_size_changed(20.0);
            o.ui.invoke_size_released();
            click(o.ui.window(), (300.0, 400.0));
        });
        step!(100, [o], {
            for c in TEXT.chars() {
                key(o.ui.window(), &c.to_string());
            }
            // Options work in the middle of typing.
            o.ui.invoke_fill_changed(filled);
            o.ui.invoke_outline_changed(outline);
        });
        step!(150, [o, before, snap], {
            check(o.ui.get_typing() && o.ui.get_text_value() == TEXT, format!("{name}: changing the style does not end typing"));
            changed(&o, &before, true);
            snap(o.ui.window(), &format!("text_{name}_typing.png"));
            click(o.ui.window(), EMPTY);
            o.ui.invoke_pick_tool(7);
        });
        step!(150, [o, before, snap], {
            snap(o.ui.window(), &format!("text_{name}_done.png"));
            let n = changed(&o, &before, false);
            check(n < 1200, format!("{name}: finished text looks like it did while typing ({n} pixels differ)"));
            o.ui.invoke_undo();
            check(!o.ui.get_can_undo(), format!("{name}: placing, typing and styling is one undo step"));
        });
    }
    let sett = settings.clone();
    step!(50, [o, sett], {
        check(!sett.borrow().text_outline, "the last outline choice is remembered".into());
        // The switch itself, with the mouse and in the middle of typing.
        o.ui.invoke_pick_tool(7);
        o.ui.invoke_fill_changed(false);
        click(o.ui.window(), (300.0, 400.0));
    });
    step!(100, [o], {
        key(o.ui.window(), "a");
        click(o.ui.window(), (551.0, 75.0));
    });
    step!(100, [o, sett], {
        key(o.ui.window(), "b");
        check(o.ui.get_typing() && o.ui.get_text_value() == "ab" && o.ui.get_outlined() && sett.borrow().text_outline, format!("clicking Outline while typing switches it on and typing goes on (\"{}\")", o.ui.get_text_value()));
        click(o.ui.window(), EMPTY);
        // The narrowest window with the most options in the toolbar.
        o.ui.invoke_pick_tool(12);
    });
    step!(100, [o], {
        drag(o.ui.window(), (200.0, 200.0), (900.0, 600.0));
        o.ui.window().set_size(LogicalSize::new(900.0, 560.0));
    });
    step!(150, [o, snap], {
        snap(o.ui.window(), "editor_narrow_crop.png");
        o.ui.invoke_pick_tool(7);
        click(o.ui.window(), (450.0, 300.0));
    });
    step!(150, [o, snap], {
        key(o.ui.window(), "x");
        snap(o.ui.window(), "editor_narrow.png");
        let _ = o.ui.hide();
    });

    // ---- tools that are switched off
    let few = Rc::new(RefCell::new(Settings { folder: saved.clone(), ..Default::default() }));
    for t in [Tool::Arrow, Tool::Line, Tool::Ellipse, Tool::Marker, Tool::Blur, Tool::Pixelate, Tool::Crop] {
        few.borrow_mut().show_tool(t, false);
    }
    let h = quietly(|| Editor::new(Media::Image(Arc::new(picture.clone())), None, few.clone()))?;
    off(h.ui.window(), Some((1000.0, 640.0)));
    h.ui.show()?;
    step!(200, [h, snap], {
        snap(h.ui.window(), "editor_few_tools.png");
        check(h.ui.get_tool() == 3, format!("the editor starts with the first tool that is on ({})", h.ui.get_tool()));
        key(h.ui.window(), "x");
        check(h.ui.get_tool() == 3, "the key of a tool that is off does nothing".into());
        key(h.ui.window(), "r");
        check(h.ui.get_tool() == 11, "the key of a tool that is on still works".into());
        few.borrow_mut().show_tool(Tool::Redact, false);
        few.borrow_mut().show_tool(Tool::Crop, true);
        h.tools_changed();
        check(h.ui.get_tool() == 0, "switching off the current tool goes back to Select".into());
        key(h.ui.window(), "c");
        check(h.ui.get_tool() == 12, "a tool can be switched on while the editor is open".into());
    });
    step!(100, [h, snap], {
        snap(h.ui.window(), "editor_few_tools_changed.png");
        let _ = h.ui.hide();
    });

    // ---- closing with unsaved changes
    let c = quietly(|| Editor::new(Media::Image(Arc::new(picture.clone())), None, settings.clone()))?;
    off(c.ui.window(), Some((1000.0, 640.0)));
    c.ui.show()?;
    let before = Rc::new(std::cell::Cell::new(0));
    let count = move |d: &PathBuf| std::fs::read_dir(d).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "png")).count();
    step!(200, [c, before, saved], {
        before.set(count(&saved));
        key(c.ui.window(), "b");
        drag(c.ui.window(), (300.0, 200.0), (500.0, 400.0));
        c.ui.window().dispatch_event(E::CloseRequested);
    });
    step!(150, [c, snap], {
        snap(c.ui.window(), "editor_close.png");
        println!("{}  closing asks first", if c.ui.window().is_visible() && !c.ui.get_question().is_empty() { "ok   " } else { "FAIL " });
        c.ui.invoke_answer(2);
    });
    step!(1000, [c, before, saved], {
        println!("{}  answering Save saves and closes", if !c.ui.window().is_visible() && count(&saved) == before.get() + 1 { "ok   " } else { "FAIL " });
    });

    // ---- the small windows
    let pv = helper(PreviewWindow::new)?;
    let (a, b) = picture.fit(280, 140);
    pv.set_picture(to_slint(&picture.resized(a, b)));
    pv.set_status("Copied  ·  Saved".into());
    off(pv.window(), None);
    pv.show()?;
    let note = helper(TextNote::new)?;
    note.set_text("Customer 1042\tperson2@example.com\nThis line is too long for the small window, so it has to continue on the next one.\nThird\nFourth\nFifth\nSixth\nSeventh\nEighth".into());
    note.set_status("Copied  ·  8 lines".into());
    off(note.window(), None);
    note.show()?;
    let none = helper(TextNote::new)?;
    none.set_status("No text found. Nothing was copied.".into());
    let closed = Rc::new(RefCell::new(0));
    let n = closed.clone();
    none.on_dismiss(move || *n.borrow_mut() += 1);
    off(none.window(), None);
    none.show()?;
    let bar = helper(RecorderBar::new)?;
    bar.set_time("0:07.4".into());
    off(bar.window(), None);
    bar.show()?;
    let bar2 = helper(RecorderBar::new)?;
    bar2.set_note("Recording in ".into());
    bar2.set_countdown(3);
    off(bar2.window(), None);
    bar2.show()?;
    let pin = helper(PinWindow::new)?;
    pin.set_picture(to_slint(&picture.crop(100, 100, 420, 260)));
    off(pin.window(), Some((420.0, 260.0)));
    pin.show()?;
    let set = quietly(SettingsWindow::new)?;
    set.set_welcome(true);
    set.set_print_screen(true);
    set.set_auto_copy(true);
    set.set_folder("C:\\Users\\someone\\Pictures\\HDRSnap".into());
    set.set_version("0.1.0".into());
    set.set_hotkey_status("Working. Print Screen: screenshot, Ctrl+Print Screen: GIF, Shift+Print Screen: last area again.".into());
    set.set_screens("Screen 1: 3840 × 2160, HDR, normal white 200 nits, peak 800 nits".into());
    set.set_magnifier(1);
    set.set_tools_hidden(ModelRc::new(VecModel::from_iter((0..13).map(|i| i == 9))));
    let toggled = Rc::new(RefCell::new(Vec::new()));
    let log = toggled.clone();
    set.on_tool_toggled(move |i, on| log.borrow_mut().push((i, on)));
    off(set.window(), Some((720.0, 1330.0)));
    set.show()?;
    let hist = quietly(HistoryWindow::new)?;
    let (a, b) = picture.fit(440, 236);
    let thumb = to_slint(&picture.resized(a, b));
    let shots: Vec<Shot> = (0..7)
        .map(|i| Shot { name: "x".into(), detail: "12 minutes ago  ·  1.4 MB".into(), thumb: thumb.clone(), gif: i == 1, loaded: true })
        .collect();
    hist.set_shots(ModelRc::new(VecModel::from(shots)));
    off(hist.window(), Some((1000.0, 620.0)));
    hist.show()?;
    step!(300, [snap], {
        snap(pv.window(), "preview.png");
        snap(note.window(), "text.png");
        snap(none.window(), "text_none.png");
        click(none.window(), (150.0, 200.0));
        check(*closed.borrow() == 1, "the Close button of the text window closes it once".into());
        snap(bar.window(), "bar.png");
        snap(bar2.window(), "bar_countdown.png");
        pin.window().dispatch_event(E::PointerMoved { position: P::new(200.0, 100.0) });
        snap(pin.window(), "pin.png");
        snap(set.window(), "settings.png");
        snap(hist.window(), "history.png");
        // Arrow off and on again, Blur on, then the zoomed view.
        for at in [(318.0, 759.0), (318.0, 759.0), (658.0, 843.0), (650.0, 603.0)] {
            click(set.window(), at);
        }
        let t = toggled.borrow().clone();
        check(t == [(1, false), (1, true), (9, true)], format!("the switches of the editor tools report the right tool ({t:?})"));
        check(set.get_magnifier() == 2, format!("the zoomed view can be set to Never ({})", set.get_magnifier()));
        set.window().dispatch_event(E::PointerScrolled { position: P::new(300.0, 600.0), delta_x: 0.0, delta_y: -2000.0 });
        let set = set.clone_strong();
        let snap = snap.clone();
        Timer::single_shot(Duration::from_millis(100), move || snap(set.window(), "settings_end.png"));
    });

    // ---- the buttons of a pinned picture stay while the pointer is on them
    let pin = Rc::new(helper(PinWindow::new)?);
    pin.set_picture(to_slint(&picture.crop(100, 100, 420, 260)));
    off(pin.window(), Some((420.0, 260.0)));
    pin.show()?;
    let calls = Rc::new(RefCell::new(Vec::<&str>::new()));
    let log = |name: &'static str| {
        let calls = calls.clone();
        move || calls.borrow_mut().push(name)
    };
    pin.on_copy(log("copy"));
    pin.on_edit(log("edit"));
    pin.on_close_pin(log("close"));
    pin.on_drag_start(log("drag"));
    let seen = Rc::new(RefCell::new(String::new()));
    let look = {
        let (pin, seen) = (pin.clone(), seen.clone());
        // The bar behind the buttons is dark, the picture is white there.
        move || {
            let k = pin.window().scale_factor();
            let dark = snapshot(pin.window()).is_ok_and(|i| i.pixel((305.0 * k) as u32, (25.0 * k) as u32)[..3].iter().map(|c| *c as u32).sum::<u32>() < 200);
            seen.borrow_mut().push(if dark { 'X' } else { '-' });
        }
    };
    step!(200, [look, pin], {
        look();
        pin.window().dispatch_event(E::PointerMoved { position: P::new(200.0, 150.0) });
    });
    for i in 0..12 {
        step!(30, [look, pin], {
            look();
            // Over the picture first, then across all three buttons and the edge of the bar.
            pin.window().dispatch_event(E::PointerMoved { position: P::new(304.0 + i as f32 * 9.0, 25.0) });
        });
    }
    // The pointer rests: nothing may change by itself either.
    for _ in 0..8 {
        step!(30, [look], { look() });
    }
    step!(30, [look, pin], {
        look();
        pin.window().dispatch_event(E::PointerExited);
    });
    step!(60, [look, pin, seen], {
        look();
        let s = seen.borrow().clone();
        check(s == format!("-{}-", "X".repeat(21)), format!("pin buttons stay while the pointer is on them ({s})"));
        pin.window().dispatch_event(E::PointerMoved { position: P::new(358.0, 25.0) });
    });
    step!(60, [pin, calls, snap], {
        snap(pin.window(), "pin_buttons.png");
        for x in [322.0, 358.0, 394.0] {
            click(pin.window(), (x, 25.0));
        }
        let c = calls.borrow().join(" ");
        check(c == "edit copy close", format!("each pin button does only its own job ({c})"));
        click(pin.window(), (200.0, 150.0));
        let c = calls.borrow().last().copied().unwrap_or_default();
        check(c == "drag", format!("the picture itself can still be dragged ({c})"));
    });
    run(steps);
    slint::run_event_loop_until_quit()?;
    hdrsnap::render::release();
    Ok(())
}
