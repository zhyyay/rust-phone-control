#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect { pub left: f32, pub top: f32, pub width: f32, pub height: f32 }
impl Rect {
    pub fn right(self) -> f32 { self.left + self.width }
    pub fn bottom(self) -> f32 { self.top + self.height }
    pub fn center(self) -> (f32, f32) { (self.left + self.width / 2.0, self.top + self.height / 2.0) }
    pub fn intersects(self, other: Self) -> bool {
        self.left <= other.right() && self.right() >= other.left &&
        self.top <= other.bottom() && self.bottom() >= other.top
    }
    pub fn expand(self, x: f32, y: f32) -> Self {
        Self { left: self.left-x, top: self.top-y, width: self.width+2.0*x, height: self.height+2.0*y }
    }
}
