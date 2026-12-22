//! The editable document: annotations, crop, trim, undo, and how mouse input changes them.
//! Coordinates are image pixels as f32. No drawing and no windows in here.

use serde::{Deserialize, Serialize};

pub type Pt = (f32, f32);

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn from_points(a: Pt, b: Pt) -> Self {
        Self { x: a.0.min(b.0), y: a.1.min(b.1), w: (a.0 - b.0).abs(), h: (a.1 - b.1).abs() }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, p: Pt, slack: f32) -> bool {
        p.0 >= self.x - slack && p.0 <= self.right() + slack && p.1 >= self.y - slack && p.1 <= self.bottom() + slack
    }
    pub fn clip(&self, w: f32, h: f32) -> RectF {
        let (x0, y0) = (self.x.clamp(0.0, w), self.y.clamp(0.0, h));
        let (x1, y1) = (self.right().clamp(0.0, w), self.bottom().clamp(0.0, h));
        RectF::new(x0, y0, x1 - x0, y1 - y0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tool {
    Select,
    Arrow,
    Line,
    Box,
    Ellipse,
    Pen,
    Marker,
    Text,
    Step,
    Blur,
    Pixelate,
    Redact,
    Crop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hide {
    Blur,
    Pixelate,
    Solid,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub color: [u8; 3],
    /// Line width, or base size for text and step markers, in image pixels.
    pub size: f32,
    pub filled: bool,
    /// Only for text without a filled background: a thin contrasting line around the letters.
    pub outline: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Line { a: Pt, b: Pt, arrow: bool },
    Box(RectF),
    Ellipse(RectF),
    Pen(Vec<Pt>),
    Marker(Vec<Pt>),
    /// `size` is the measured extent, kept up to date by the editor.
    Text { at: Pt, text: String, size: (f32, f32) },
    Step { at: Pt, n: u32 },
    Hide { rect: RectF, mode: Hide },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: u64,
    pub shape: Shape,
    pub style: Style,
    /// Visible time range in ms on the recording's own timeline. None: always.
    pub time: Option<(u32, u32)>,
}

pub fn text_px(size: f32) -> f32 {
    size * 4.0 + 8.0
}
pub fn step_radius(size: f32) -> f32 {
    size * 2.0 + 10.0
}
pub fn marker_width(size: f32) -> f32 {
    size * 3.0 + 8.0
}

fn seg_dist(p: Pt, a: Pt, b: Pt) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx * dx + dy * dy;
    let t = if len == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len).clamp(0.0, 1.0) };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

impl Item {
    pub fn bounds(&self) -> RectF {
        match &self.shape {
            Shape::Line { a, b, .. } => RectF::from_points(*a, *b),
            Shape::Box(r) | Shape::Ellipse(r) | Shape::Hide { rect: r, .. } => *r,
            Shape::Pen(p) | Shape::Marker(p) => {
                let (mut a, mut b) = ((f32::MAX, f32::MAX), (f32::MIN, f32::MIN));
                for q in p {
                    a = (a.0.min(q.0), a.1.min(q.1));
                    b = (b.0.max(q.0), b.1.max(q.1));
                }
                if p.is_empty() { RectF::default() } else { RectF::from_points(a, b) }
            }
            Shape::Text { at, size, .. } => RectF::new(at.0, at.1, size.0, size.1),
            Shape::Step { at, .. } => {
                let r = step_radius(self.style.size);
                RectF::new(at.0 - r, at.1 - r, r * 2.0, r * 2.0)
            }
        }
    }

    pub fn visible_at(&self, ms: u32) -> bool {
        self.time.is_none_or(|(a, b)| ms >= a && ms < b)
    }

    fn hit(&self, p: Pt, slack: f32) -> bool {
        let reach = slack + self.style.size / 2.0;
        match &self.shape {
            Shape::Line { a, b, .. } => seg_dist(p, *a, *b) <= reach,
            Shape::Pen(v) | Shape::Marker(v) => {
                let reach = if matches!(self.shape, Shape::Marker(_)) { slack + marker_width(self.style.size) / 2.0 } else { reach };
                v.windows(2).any(|s| seg_dist(p, s[0], s[1]) <= reach) || v.first().is_some_and(|a| seg_dist(p, *a, *a) <= reach)
            }
            Shape::Box(r) if !self.style.filled => {
                // Only the outline, so things inside a box stay reachable.
                r.contains(p, reach) && !RectF::new(r.x + reach, r.y + reach, r.w - 2.0 * reach, r.h - 2.0 * reach).contains(p, 0.0)
            }
            Shape::Ellipse(r) => {
                let (rx, ry) = ((r.w / 2.0).max(1.0), (r.h / 2.0).max(1.0));
                let d = ((p.0 - r.x - rx) / rx).hypot((p.1 - r.y - ry) / ry);
                let tol = reach / rx.min(ry);
                if self.style.filled { d <= 1.0 + tol } else { (d - 1.0).abs() <= tol }
            }
            _ => self.bounds().contains(p, slack),
        }
    }

    fn translate(&mut self, dx: f32, dy: f32) {
        let mv = |p: &mut Pt| *p = (p.0 + dx, p.1 + dy);
        match &mut self.shape {
            Shape::Line { a, b, .. } => {
                mv(a);
                mv(b);
            }
            Shape::Box(r) | Shape::Ellipse(r) | Shape::Hide { rect: r, .. } => {
                r.x += dx;
                r.y += dy;
            }
            Shape::Pen(v) | Shape::Marker(v) => v.iter_mut().for_each(mv),
            Shape::Text { at, .. } | Shape::Step { at, .. } => mv(at),
        }
    }

    /// Draggable points: line ends, or corners and edge centres of rectangles.
    pub fn handles(&self) -> Vec<Pt> {
        match &self.shape {
            Shape::Line { a, b, .. } => vec![*a, *b],
            Shape::Box(r) | Shape::Ellipse(r) | Shape::Hide { rect: r, .. } => rect_handles(r),
            _ => vec![],
        }
    }

    fn drag_handle(&mut self, i: usize, p: Pt) {
        match &mut self.shape {
            Shape::Line { a, b, .. } => *(if i == 0 { a } else { b }) = p,
            Shape::Box(r) | Shape::Ellipse(r) | Shape::Hide { rect: r, .. } => *r = resize(r, i, p),
            _ => {}
        }
    }
}

/// Clockwise from top left: corners at even, edges at odd positions.
pub fn rect_handles(r: &RectF) -> Vec<Pt> {
    let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    vec![
        (r.x, r.y),
        (cx, r.y),
        (r.right(), r.y),
        (r.right(), cy),
        (r.right(), r.bottom()),
        (cx, r.bottom()),
        (r.x, r.bottom()),
        (r.x, cy),
    ]
}

fn resize(r: &RectF, i: usize, p: Pt) -> RectF {
    let (mut a, mut b) = ((r.x, r.y), (r.right(), r.bottom()));
    if matches!(i, 0 | 6 | 7) {
        a.0 = p.0.min(b.0 - 2.0);
    }
    if matches!(i, 2..=4) {
        b.0 = p.0.max(a.0 + 2.0);
    }
    if matches!(i, 0..=2) {
        a.1 = p.1.min(b.1 - 2.0);
    }
    if matches!(i, 4..=6) {
        b.1 = p.1.max(a.1 + 2.0);
    }
    RectF::from_points(a, b)
}

/// The part of the document that undo covers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Content {
    pub items: Vec<Item>,
    pub crop: Option<RectF>,
    /// Kept part of a recording in ms.
    pub trim: Option<(u32, u32)>,
}

#[derive(Clone, Debug)]
enum Drag {
    None,
    /// Drawing a new item from this point.
    New(Pt),
    Move { last: Pt },
    Handle(usize),
    CropNew(Pt),
    CropHandle(usize),
    CropMove { last: Pt },
}

/// What the editor window should do after a click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Nothing,
    /// Open the text field for this item.
    EditText(u64),
}

pub struct Document {
    pub w: f32,
    pub h: f32,
    pub content: Content,
    pub tool: Tool,
    pub style: Style,
    pub selected: Option<u64>,
    undo: Vec<Content>,
    redo: Vec<Content>,
    drag: Drag,
    before: Option<Content>,
    /// Last style per kind of tool, so the highlighter can be yellow while arrows stay red.
    styles: [Style; 4],
    next_id: u64,
    /// Bumps on every visible change.
    pub revision: u64,
    /// Bumps only when exported content changed.
    content_revision: u64,
}

fn style_group(t: Tool) -> usize {
    match t {
        Tool::Marker => 1,
        Tool::Blur | Tool::Pixelate => 2,
        Tool::Redact => 3,
        _ => 0,
    }
}

impl Document {
    pub fn new(w: u32, h: u32) -> Self {
        // Bigger pictures get thicker default lines so they look alike on screen.
        let size = ((w.max(h) as f32 / 480.0).round()).clamp(3.0, 8.0);
        let style = Style { color: [255, 59, 72], size, filled: false, outline: false };
        Self {
            w: w as f32,
            h: h as f32,
            content: Content::default(),
            tool: Tool::Arrow,
            style,
            styles: [style, Style { color: [255, 214, 10], ..style }, Style { size: size.max(5.0), ..style }, Style { color: [20, 21, 25], ..style }],
            selected: None,
            undo: vec![],
            redo: vec![],
            drag: Drag::None,
            before: None,
            next_id: 1,
            revision: 0,
            content_revision: 0,
        }
    }

    /// Whether new texts get an outline.
    pub fn with_outline(mut self, on: bool) -> Self {
        self.style.outline = on;
        self.styles.iter_mut().for_each(|s| s.outline = on);
        self
    }

    pub fn revision_of_content(&self) -> u64 {
        self.content_revision
    }

    pub fn is_dragging(&self) -> bool {
        !matches!(self.drag, Drag::None)
    }

    fn touch(&mut self) {
        self.revision += 1;
    }

    /// Runs a change as one undo step. No step is recorded when nothing changed.
    pub fn change(&mut self, f: impl FnOnce(&mut Content)) {
        let old = self.content.clone();
        f(&mut self.content);
        self.commit(old);
    }

    fn commit(&mut self, old: Content) {
        if old != self.content {
            self.undo.push(old);
            if self.undo.len() > 200 {
                self.undo.remove(0);
            }
            self.redo.clear();
            self.content_revision += 1;
            self.touch();
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    fn swap(&mut self, back: bool) {
        self.cancel_drag();
        let (from, to) = if back { (&mut self.undo, &mut self.redo) } else { (&mut self.redo, &mut self.undo) };
        if let Some(c) = from.pop() {
            to.push(std::mem::replace(&mut self.content, c));
            self.content_revision += 1;
            if self.selected.is_some_and(|id| self.item(id).is_none()) {
                self.select(None);
            }
            self.touch();
        }
    }
    pub fn undo(&mut self) {
        self.swap(true);
    }
    pub fn redo(&mut self) {
        self.swap(false);
    }

    pub fn item(&self, id: u64) -> Option<&Item> {
        self.content.items.iter().find(|i| i.id == id)
    }
    pub fn selected_item(&self) -> Option<&Item> {
        self.item(self.selected?)
    }

    /// Shows the style of the selected item, or the tool's own style again when nothing is selected.
    pub fn select(&mut self, id: Option<u64>) {
        self.selected = id;
        if let Some(i) = self.selected_item() {
            self.style = i.style;
        } else if self.tool != Tool::Select {
            self.style = self.styles[style_group(self.tool)];
        }
    }

    fn sel_mut(&mut self) -> Option<&mut Item> {
        let id = self.selected?;
        self.content.items.iter_mut().find(|i| i.id == id)
    }

    pub fn set_tool(&mut self, t: Tool) {
        self.cancel_drag();
        self.tool = t;
        if t != Tool::Select {
            self.select(None);
        }
        self.touch();
    }

    /// The next item of the same kind looks like the one that was just styled.
    fn remember_style(&mut self) {
        let g = match self.selected_item().map(|i| &i.shape) {
            Some(Shape::Marker(_)) => 1,
            Some(Shape::Hide { mode: Hide::Solid, .. }) => 3,
            Some(Shape::Hide { .. }) => 2,
            Some(_) => 0,
            None if self.tool == Tool::Select => return,
            None => style_group(self.tool),
        };
        self.styles[g] = self.style;
    }

    /// Placing a text and typing it is one undo step, so styling it before it has any letters is not another one.
    fn restyled_new_text(&mut self, f: &impl Fn(&mut Style)) -> bool {
        match self.sel_mut() {
            Some(Item { shape: Shape::Text { text, .. }, style, .. }) if text.is_empty() => f(style),
            _ => return false,
        }
        self.content_revision += 1;
        true
    }

    /// Changes the current style and the selected item with it.
    pub fn set_style(&mut self, f: impl Fn(&mut Style)) {
        f(&mut self.style);
        self.remember_style();
        if self.restyled_new_text(&f) {
        } else if let Some(id) = self.selected {
            self.change(|c| {
                if let Some(i) = c.items.iter_mut().find(|i| i.id == id) {
                    f(&mut i.style)
                }
            });
        }
        self.touch();
    }

    /// Like `set_style`, but many calls (a slider being dragged) become one undo step at `end_live`.
    pub fn set_style_live(&mut self, f: impl Fn(&mut Style)) {
        f(&mut self.style);
        self.remember_style();
        if self.restyled_new_text(&f) {
        } else if self.selected.is_some() && !self.is_dragging() {
            if self.before.is_none() {
                self.before = Some(self.content.clone());
            }
            if let Some(i) = self.sel_mut() {
                f(&mut i.style);
            }
        }
        self.touch();
    }

    pub fn end_live(&mut self) {
        if !self.is_dragging()
            && let Some(old) = self.before.take()
        {
            self.commit(old);
        }
    }

    pub fn delete_selected(&mut self) {
        if let Some(id) = self.selected {
            self.select(None);
            self.change(|c| c.items.retain(|i| i.id != id));
        }
    }

    pub fn duplicate_selected(&mut self) {
        if let Some(mut i) = self.selected_item().cloned() {
            i.id = self.next_id;
            self.next_id += 1;
            i.translate(16.0, 16.0);
            self.selected = Some(i.id);
            self.change(|c| c.items.push(i));
        }
    }

    pub fn nudge(&mut self, dx: f32, dy: f32) {
        if let Some(id) = self.selected {
            self.change(|c| c.items.iter_mut().filter(|i| i.id == id).for_each(|i| i.translate(dx, dy)));
        }
    }

    pub fn set_selected_time(&mut self, t: Option<(u32, u32)>) {
        if let Some(id) = self.selected {
            self.change(|c| c.items.iter_mut().filter(|i| i.id == id).for_each(|i| i.time = t));
        }
    }

    pub fn set_text(&mut self, id: u64, text: &str, size: (f32, f32)) {
        let empty = text.trim().is_empty();
        let fresh = matches!(self.item(id).map(|i| &i.shape), Some(Shape::Text { text, .. }) if text.is_empty());
        if fresh {
            // Placing and typing is one step for the user, so drop the step made when placing.
            if empty {
                self.content.items.retain(|i| i.id != id);
                self.undo.pop();
                self.select(None);
                self.touch();
                return;
            }
            if let Some(old) = self.undo.pop() {
                self.apply_text(id, text, size);
                self.undo.push(old);
                self.content_revision += 1;
                self.touch();
            }
            return;
        }
        if empty {
            self.select(None);
            self.change(|c| c.items.retain(|i| i.id != id));
        } else {
            let old = self.content.clone();
            self.apply_text(id, text, size);
            self.commit(old);
        }
    }

    fn apply_text(&mut self, id: u64, new: &str, new_size: (f32, f32)) {
        for i in self.content.items.iter_mut().filter(|i| i.id == id) {
            if let Shape::Text { text, size, .. } = &mut i.shape {
                *text = new.to_string();
                *size = new_size;
            }
        }
    }

    /// Refreshes measured text sizes, for example after the size slider moved.
    pub fn remeasure(&mut self, f: impl Fn(&str, f32) -> (f32, f32)) {
        for i in &mut self.content.items {
            if let Shape::Text { text, size, .. } = &mut i.shape {
                *size = f(text, i.style.size);
            }
        }
    }

    /// New items look like the tool says, even if an item with another style was selected before.
    fn add(&mut self, shape: Shape) -> u64 {
        self.style = self.styles[style_group(self.tool)];
        let id = self.next_id;
        self.next_id += 1;
        self.content.items.push(Item { id, shape, style: self.style, time: None });
        id
    }

    fn next_step(&self) -> u32 {
        self.content.items.iter().filter_map(|i| if let Shape::Step { n, .. } = i.shape { Some(n) } else { None }).max().unwrap_or(0) + 1
    }

    fn grab_handle(&mut self, p: Pt, slack: f32) -> bool {
        let Some(i) = self.selected_item() else { return false };
        let Some(h) = i.handles().iter().position(|h| (h.0 - p.0).hypot(h.1 - p.1) <= slack * 1.6) else { return false };
        self.before = Some(self.content.clone());
        self.drag = Drag::Handle(h);
        true
    }

    /// Selects and moves what is under the pointer. The select tool does this, and Ctrl with every other tool.
    pub fn grab(&mut self, p: Pt, slack: f32, ms: u32) {
        self.cancel_drag();
        if self.grab_handle(p, slack) {
            return;
        }
        let hit = self.content.items.iter().rev().find(|i| i.visible_at(ms) && i.hit(p, slack)).map(|i| i.id);
        self.select(hit);
        if hit.is_some() {
            self.before = Some(self.content.clone());
            self.drag = Drag::Move { last: p };
        }
        self.touch();
    }

    fn text_at(&self, p: Pt, slack: f32, ms: u32) -> Option<u64> {
        let hit = |i: &&Item| matches!(i.shape, Shape::Text { .. }) && i.visible_at(ms) && i.hit(p, slack);
        self.content.items.iter().rev().find(hit).map(|i| i.id)
    }

    /// Second click of a double click: returns the text under the pointer, with every tool. Whatever the two
    /// clicks did (a dot, a number, a tiny move) is taken back. `rev`: `revision_of_content` before the first one.
    pub fn double_click(&mut self, p: Pt, slack: f32, ms: u32, rev: u64) -> Option<u64> {
        let id = self.text_at(p, slack, ms)?;
        self.cancel_drag();
        if self.content_revision == rev + 1 {
            self.undo();
            self.redo.pop();
        }
        self.select(Some(id));
        self.touch();
        Some(id)
    }

    /// `slack`: grab distance in image pixels, about 6 screen pixels. `ms`: current time in a recording.
    pub fn press(&mut self, p: Pt, slack: f32, ms: u32) -> Click {
        if self.tool == Tool::Select {
            self.grab(p, slack, ms);
            return Click::Nothing;
        }
        self.cancel_drag();
        // Handles of the current selection work with every tool.
        if self.grab_handle(p, slack) {
            return Click::Nothing;
        }
        let old = self.content.clone();
        let inside = (p.0.clamp(0.0, self.w), p.1.clamp(0.0, self.h));
        match self.tool {
            Tool::Crop => {
                if let Some(c) = self.content.crop {
                    if let Some(h) = rect_handles(&c).iter().position(|h| (h.0 - p.0).hypot(h.1 - p.1) <= slack * 1.8) {
                        self.drag = Drag::CropHandle(h);
                    } else if c.contains(p, 0.0) {
                        self.drag = Drag::CropMove { last: p };
                    } else {
                        self.drag = Drag::CropNew(inside);
                    }
                } else {
                    self.drag = Drag::CropNew(inside);
                }
                self.before = Some(old);
            }
            Tool::Text => {
                // Clicking existing text edits it.
                if let Some(id) = self.text_at(p, slack, ms) {
                    self.select(Some(id));
                    self.touch();
                    return Click::EditText(id);
                }
                self.select(None);
                let h = text_px(self.style.size) * 1.33;
                let id = self.add(Shape::Text { at: (p.0, p.1 - h / 2.0), text: String::new(), size: (0.0, h) });
                self.selected = Some(id);
                self.commit(old);
                return Click::EditText(id);
            }
            Tool::Step => {
                let id = self.add(Shape::Step { at: p, n: self.next_step() });
                self.selected = Some(id);
                self.before = Some(old);
                self.drag = Drag::Move { last: p };
            }
            _ => {
                let r = RectF::new(p.0, p.1, 0.0, 0.0);
                let shape = match self.tool {
                    Tool::Arrow => Shape::Line { a: p, b: p, arrow: true },
                    Tool::Line => Shape::Line { a: p, b: p, arrow: false },
                    Tool::Box => Shape::Box(r),
                    Tool::Ellipse => Shape::Ellipse(r),
                    Tool::Pen => Shape::Pen(vec![p]),
                    Tool::Marker => Shape::Marker(vec![p]),
                    Tool::Blur => Shape::Hide { rect: r, mode: Hide::Blur },
                    Tool::Pixelate => Shape::Hide { rect: r, mode: Hide::Pixelate },
                    _ => Shape::Hide { rect: r, mode: Hide::Solid },
                };
                let id = self.add(shape);
                self.selected = Some(id);
                self.before = Some(old);
                self.drag = Drag::New(p);
            }
        }
        self.touch();
        Click::Nothing
    }

    /// `constrain` (Shift) gives squares, circles and 45 degree lines.
    pub fn drag_to(&mut self, p: Pt, constrain: bool) {
        let (w, h) = (self.w, self.h);
        let inside = (p.0.clamp(0.0, w), p.1.clamp(0.0, h));
        match self.drag.clone() {
            Drag::None => return,
            Drag::New(from) => {
                if let Some(i) = self.sel_mut() {
                    match &mut i.shape {
                        Shape::Line { b, .. } => *b = if constrain { snap45(from, p) } else { p },
                        Shape::Box(r) | Shape::Ellipse(r) | Shape::Hide { rect: r, .. } => {
                            *r = RectF::from_points(from, if constrain { square(from, p) } else { p })
                        }
                        Shape::Pen(v) | Shape::Marker(v) => {
                            if constrain {
                                v.truncate(1);
                                v.push(snap45(from, p));
                            } else if v.last().is_none_or(|q| (q.0 - p.0).hypot(q.1 - p.1) > 1.0) {
                                v.push(p);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Drag::Move { last } => {
                if let Some(i) = self.sel_mut() {
                    i.translate(p.0 - last.0, p.1 - last.1);
                }
                self.drag = Drag::Move { last: p };
            }
            Drag::Handle(n) => {
                if let Some(i) = self.sel_mut() {
                    let q = match (&i.shape, constrain) {
                        (Shape::Line { a, b, .. }, true) => snap45(if n == 0 { *b } else { *a }, p),
                        _ => p,
                    };
                    i.drag_handle(n, q);
                }
            }
            Drag::CropNew(from) => {
                let r = RectF::from_points(from, if constrain { square(from, inside) } else { inside });
                self.content.crop = Some(r.clip(w, h));
            }
            Drag::CropHandle(n) => {
                if let Some(c) = self.content.crop {
                    self.content.crop = Some(resize(&c, n, inside));
                }
            }
            Drag::CropMove { last } => {
                if let Some(c) = &mut self.content.crop {
                    c.x = (c.x + p.0 - last.0).clamp(0.0, w - c.w);
                    c.y = (c.y + p.1 - last.1).clamp(0.0, h - c.h);
                }
                self.drag = Drag::CropMove { last: p };
            }
        }
        self.touch();
    }

    pub fn release(&mut self) {
        let drag = std::mem::replace(&mut self.drag, Drag::None);
        let Some(old) = self.before.take() else { return };
        if let Drag::New(_) = drag {
            // A plain click with a drawing tool leaves nothing behind.
            let tiny = self.selected_item().is_some_and(|i| {
                let b = i.bounds();
                !matches!(i.shape, Shape::Pen(_) | Shape::Marker(_)) && b.w < 3.0 && b.h < 3.0
            });
            if tiny {
                self.content = old;
                self.selected = None;
                self.touch();
                return;
            }
            if self.selected_item().is_some_and(|i| matches!(i.shape, Shape::Pen(_) | Shape::Marker(_))) {
                self.selected = None; // Freehand strokes usually come in series.
            }
        }
        if let Some(c) = self.content.crop {
            // Whole pixels, and drop accidental slivers or a crop that covers everything.
            let c = RectF::from_points((c.x.round(), c.y.round()), (c.right().round(), c.bottom().round()));
            let all = c.x <= 0.0 && c.y <= 0.0 && c.w >= self.w && c.h >= self.h;
            self.content.crop = if c.w < 4.0 || c.h < 4.0 { old.crop } else if all { None } else { Some(c) };
        }
        self.commit(old);
        self.touch();
    }

    pub fn cancel_drag(&mut self) {
        self.drag = Drag::None;
        if let Some(old) = self.before.take() {
            self.content = old;
            if self.selected.is_some_and(|id| self.item(id).is_none()) {
                self.select(None);
            }
            self.touch();
        }
    }

    /// Area that will be exported, in whole pixels.
    pub fn output_rect(&self) -> RectF {
        self.content.crop.unwrap_or(RectF::new(0.0, 0.0, self.w, self.h))
    }
}

fn square(from: Pt, p: Pt) -> Pt {
    let (dx, dy) = (p.0 - from.0, p.1 - from.1);
    let d = dx.abs().max(dy.abs());
    (from.0 + d * if dx < 0.0 { -1.0 } else { 1.0 }, from.1 + d * if dy < 0.0 { -1.0 } else { 1.0 })
}

fn snap45(from: Pt, p: Pt) -> Pt {
    let (dx, dy) = (p.0 - from.0, p.1 - from.1);
    let step = std::f32::consts::FRAC_PI_4;
    let a = (dy.atan2(dx) / step).round() * step;
    // Project onto the snapped direction so the end stays under the pointer.
    let len = dx * a.cos() + dy * a.sin();
    (from.0 + len * a.cos(), from.1 + len * a.sin())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draw(d: &mut Document, t: Tool, a: Pt, b: Pt) {
        d.set_tool(t);
        d.press(a, 4.0, 0);
        d.drag_to(((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0), false);
        d.drag_to(b, false);
        d.release();
    }

    #[test]
    fn drawing_is_one_undo_step() {
        let mut d = Document::new(800, 600);
        draw(&mut d, Tool::Box, (10.0, 10.0), (110.0, 60.0));
        draw(&mut d, Tool::Arrow, (200.0, 200.0), (300.0, 300.0));
        assert_eq!(d.content.items.len(), 2);
        d.undo();
        assert_eq!(d.content.items.len(), 1);
        d.undo();
        assert!(d.content.items.is_empty() && !d.can_undo());
        d.redo();
        d.redo();
        assert_eq!(d.content.items.len(), 2);
        assert_eq!(d.content.items[0].bounds(), RectF::new(10.0, 10.0, 100.0, 50.0));
    }

    #[test]
    fn plain_click_leaves_nothing() {
        let mut d = Document::new(800, 600);
        draw(&mut d, Tool::Box, (10.0, 10.0), (11.0, 11.0));
        assert!(d.content.items.is_empty() && !d.can_undo());
    }

    #[test]
    fn select_move_resize_delete() {
        let mut d = Document::new(800, 600);
        draw(&mut d, Tool::Box, (100.0, 100.0), (200.0, 200.0));
        d.set_tool(Tool::Select);
        d.press((150.0, 150.0), 4.0, 0);
        assert_eq!(d.selected, None, "the middle of an unfilled box is not a hit");
        d.release();
        draw(&mut d, Tool::Select, (100.0, 150.0), (110.0, 170.0));
        assert_eq!(d.content.items[0].bounds(), RectF::new(110.0, 120.0, 100.0, 100.0));
        d.press((210.0, 220.0), 4.0, 0);
        d.drag_to((260.0, 240.0), false);
        d.release();
        assert_eq!(d.content.items[0].bounds(), RectF::new(110.0, 120.0, 150.0, 120.0));
        d.delete_selected();
        assert!(d.content.items.is_empty());
        d.undo();
        assert_eq!(d.content.items.len(), 1);
    }

    #[test]
    fn text_placing_and_typing_is_one_step_and_empty_text_vanishes() {
        let mut d = Document::new(800, 600);
        d.set_tool(Tool::Text);
        let Click::EditText(id) = d.press((50.0, 50.0), 4.0, 0) else { panic!() };
        d.set_text(id, "  ", (0.0, 0.0));
        assert!(d.content.items.is_empty() && !d.can_undo());
        let Click::EditText(id) = d.press((50.0, 50.0), 4.0, 0) else { panic!() };
        d.set_text(id, "Hello", (60.0, 30.0));
        assert_eq!(d.content.items.len(), 1);
        assert_eq!(d.press((60.0, 50.0), 4.0, 0), Click::EditText(id));
        d.set_text(id, "Hello you", (90.0, 30.0));
        d.undo();
        assert!(matches!(&d.content.items[0].shape, Shape::Text { text, .. } if text == "Hello"));
        d.undo();
        assert!(d.content.items.is_empty() && !d.can_undo());
    }

    #[test]
    fn styling_a_text_while_typing_it_is_not_an_undo_step() {
        let mut d = Document::new(800, 600).with_outline(true);
        d.set_tool(Tool::Text);
        let Click::EditText(id) = d.press((50.0, 50.0), 4.0, 0) else { panic!() };
        assert!(d.item(id).unwrap().style.outline);
        d.set_style(|s| s.outline = false);
        d.set_style_live(|s| s.size = 9.0);
        d.end_live();
        d.set_text(id, "Hello", (60.0, 30.0));
        let s = d.item(id).unwrap().style;
        assert_eq!((s.outline, s.size), (false, 9.0));
        d.undo();
        assert!(d.content.items.is_empty() && !d.can_undo());
        // Restyling a finished text is a step, and the next text looks the same.
        d.redo();
        d.select(Some(id));
        d.set_style(|s| s.outline = true);
        d.undo();
        assert!(!d.item(id).unwrap().style.outline);
        d.set_tool(Tool::Text);
        assert!(d.style.outline);
    }

    #[test]
    fn tools_remember_their_style() {
        let mut d = Document::new(800, 600);
        let red = d.style.color;
        d.set_tool(Tool::Redact);
        assert_eq!(d.style.color, [20, 21, 25]);
        d.set_tool(Tool::Marker);
        assert_eq!(d.style.color, [255, 214, 10]);
        d.set_style(|s| s.color = [1, 2, 3]);
        d.set_tool(Tool::Box);
        assert_eq!(d.style.color, red);
        // Recoloring a selected box also applies to the next arrow, but not to the highlighter.
        draw(&mut d, Tool::Box, (10.0, 10.0), (110.0, 60.0));
        d.set_style(|s| s.color = [9, 9, 9]);
        d.set_tool(Tool::Arrow);
        assert_eq!(d.style.color, [9, 9, 9]);
        d.set_tool(Tool::Marker);
        assert_eq!(d.style.color, [1, 2, 3]);
    }

    fn with_text(tool: Tool) -> (Document, u64) {
        let mut d = Document::new(800, 600);
        d.set_tool(Tool::Text);
        let Click::EditText(id) = d.press((50.0, 50.0), 4.0, 0) else { panic!() };
        d.set_text(id, "Hello", (60.0, 30.0));
        d.set_tool(tool);
        (d, id)
    }

    #[test]
    fn grabbing_moves_with_every_tool_and_keeps_the_tools_style() {
        use Tool::*;
        for tool in [Select, Arrow, Line, Box, Ellipse, Pen, Marker, Text, Step, Blur, Pixelate, Redact, Crop] {
            let mut d = Document::new(800, 600);
            draw(&mut d, Tool::Redact, (100.0, 100.0), (200.0, 150.0));
            d.set_tool(tool);
            let style = d.style;
            d.grab((150.0, 120.0), 4.0, 0);
            d.drag_to((180.0, 160.0), false);
            d.release();
            assert_eq!(d.tool, tool);
            assert_eq!(d.content.items.len(), 1);
            assert_eq!(d.content.items[0].bounds(), RectF::new(130.0, 140.0, 100.0, 50.0), "{tool:?}");
            assert_eq!(d.style, d.content.items[0].style, "the moved item can be restyled");
            // Nothing under the pointer: nothing is drawn, and the tool looks as before.
            d.grab((500.0, 500.0), 4.0, 0);
            d.drag_to((600.0, 600.0), false);
            d.release();
            assert_eq!((d.content.items.len(), d.selected, d.content.crop), (1, None, None));
            assert!(tool == Select || d.style == style, "{tool:?}");
            d.undo();
            assert_eq!(d.content.items[0].bounds(), RectF::new(100.0, 100.0, 100.0, 50.0));
        }
        // Drawing right after moving uses the tool's style as well.
        let mut d = Document::new(800, 600);
        draw(&mut d, Tool::Redact, (100.0, 100.0), (200.0, 150.0));
        d.set_tool(Tool::Box);
        let red = d.style;
        d.grab((150.0, 120.0), 4.0, 0);
        d.release();
        d.press((400.0, 400.0), 4.0, 0);
        d.drag_to((500.0, 500.0), false);
        d.release();
        assert_eq!(d.content.items[1].style, red);
    }

    #[test]
    fn double_click_edits_text_with_every_tool_and_leaves_no_marks() {
        use Tool::*;
        for tool in [Select, Arrow, Line, Box, Ellipse, Pen, Marker, Step, Blur, Pixelate, Redact, Crop] {
            let (mut d, id) = with_text(tool);
            let (before, steps) = (d.content.clone(), d.undo.len());
            let rev = d.revision_of_content();
            // The hand shakes a little during both clicks.
            d.press((60.0, 50.0), 4.0, 0);
            d.drag_to((61.0, 51.0), false);
            d.release();
            d.press((61.0, 50.0), 4.0, 0);
            d.drag_to((60.0, 51.0), false);
            assert_eq!(d.double_click((61.0, 50.0), 4.0, 0, rev), Some(id), "{tool:?}");
            d.release();
            assert_eq!(d.content, before, "{tool:?}");
            assert_eq!((d.undo.len(), d.can_redo(), d.selected, d.tool), (steps, false, Some(id), tool), "{tool:?}");
        }
        let (mut d, _) = with_text(Step);
        let rev = d.revision_of_content();
        d.press((400.0, 400.0), 4.0, 0);
        d.release();
        d.press((400.0, 400.0), 4.0, 0);
        assert_eq!(d.double_click((400.0, 400.0), 4.0, 0, rev), None);
        d.release();
        assert_eq!(d.content.items.len(), 3, "away from text both clicks count as usual");
    }

    #[test]
    fn slider_is_one_step() {
        let mut d = Document::new(800, 600);
        draw(&mut d, Tool::Box, (10.0, 10.0), (110.0, 60.0));
        for v in 5..15 {
            d.set_style_live(|s| s.size = v as f32);
        }
        d.end_live();
        assert_eq!(d.content.items[0].style.size, 14.0);
        d.undo();
        assert_eq!(d.content.items.len(), 1);
        assert_ne!(d.content.items[0].style.size, 14.0);
    }

    #[test]
    fn steps_count_up() {
        let mut d = Document::new(800, 600);
        for x in [50.0, 150.0, 250.0] {
            draw(&mut d, Tool::Step, (x, 50.0), (x, 50.0));
        }
        let n: Vec<_> = d.content.items.iter().map(|i| if let Shape::Step { n, .. } = i.shape { n } else { 0 }).collect();
        assert_eq!(n, [1, 2, 3]);
    }

    #[test]
    fn crop_stays_inside_and_full_crop_is_none() {
        let mut d = Document::new(800, 600);
        draw(&mut d, Tool::Crop, (-50.0, 100.0), (400.0, 900.0));
        assert_eq!(d.content.crop, Some(RectF::new(0.0, 100.0, 400.0, 500.0)));
        draw(&mut d, Tool::Crop, (200.0, 300.0), (900.0, 300.0));
        assert_eq!(d.content.crop, Some(RectF::new(400.0, 100.0, 400.0, 500.0)));
        d.undo();
        d.undo();
        assert_eq!(d.content.crop, None);
        draw(&mut d, Tool::Crop, (0.0, 0.0), (900.0, 900.0));
        assert_eq!(d.content.crop, None);
    }

    #[test]
    fn shift_constrains() {
        let mut d = Document::new(800, 600);
        d.set_tool(Tool::Box);
        d.press((100.0, 100.0), 4.0, 0);
        d.drag_to((160.0, 130.0), true);
        d.release();
        assert_eq!(d.content.items[0].bounds(), RectF::new(100.0, 100.0, 60.0, 60.0));
        let q = snap45((0.0, 0.0), (100.0, 8.0));
        assert!((q.0 - 100.0).abs() < 0.01 && q.1.abs() < 0.01);
    }

    #[test]
    fn timed_items_only_show_and_hit_in_their_range() {
        let mut d = Document::new(800, 600);
        draw(&mut d, Tool::Redact, (100.0, 100.0), (200.0, 200.0));
        d.set_selected_time(Some((1000, 2000)));
        assert!(!d.content.items[0].visible_at(999) && d.content.items[0].visible_at(1000) && !d.content.items[0].visible_at(2000));
        d.set_tool(Tool::Select);
        d.press((150.0, 150.0), 4.0, 0);
        assert_eq!(d.selected, None);
        d.press((150.0, 150.0), 4.0, 1500);
        assert!(d.selected.is_some());
    }
}
