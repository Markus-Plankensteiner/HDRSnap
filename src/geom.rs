//! Integer rectangles in physical pixels.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RectI {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

impl RectI {
    pub fn new(l: i32, t: i32, r: i32, b: i32) -> Self {
        Self { l, t, r, b }
    }
    pub fn from_points(a: (i32, i32), b: (i32, i32)) -> Self {
        Self { l: a.0.min(b.0), t: a.1.min(b.1), r: a.0.max(b.0), b: a.1.max(b.1) }
    }
    pub fn w(&self) -> i32 {
        self.r - self.l
    }
    pub fn h(&self) -> i32 {
        self.b - self.t
    }
    pub fn is_empty(&self) -> bool {
        self.r <= self.l || self.b <= self.t
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.l && x < self.r && y >= self.t && y < self.b
    }
    /// Overlap of two rectangles. Empty (all zero) when they do not touch.
    pub fn intersect(&self, o: &RectI) -> RectI {
        let r = RectI::new(self.l.max(o.l), self.t.max(o.t), self.r.min(o.r), self.b.min(o.b));
        if r.is_empty() { RectI::default() } else { r }
    }
    pub fn union(&self, o: &RectI) -> RectI {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        RectI::new(self.l.min(o.l), self.t.min(o.t), self.r.max(o.r), self.b.max(o.b))
    }
    pub fn offset(&self, dx: i32, dy: i32) -> RectI {
        RectI::new(self.l + dx, self.t + dy, self.r + dx, self.b + dy)
    }
    pub fn inflate(&self, d: i32) -> RectI {
        RectI::new(self.l - d, self.t - d, self.r + d, self.b + d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersect_and_union() {
        let a = RectI::new(0, 0, 10, 10);
        let b = RectI::new(5, 5, 20, 20);
        assert_eq!(a.intersect(&b), RectI::new(5, 5, 10, 10));
        assert_eq!(a.union(&b), RectI::new(0, 0, 20, 20));
        assert!(a.intersect(&RectI::new(10, 0, 20, 10)).is_empty());
    }

    #[test]
    fn points_in_any_order() {
        assert_eq!(RectI::from_points((9, 2), (1, 7)), RectI::new(1, 2, 9, 7));
    }
}
